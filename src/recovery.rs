//! Bounded committed-PDF checkpoints. No native handles, drafts or history.
use crate::{settings::Error, snapshot_store};
use paperflow_edit::{digest, session::Key};
use serde_json::{Value, json};
use std::{
    collections::{HashMap, VecDeque},
    fs::{self, File, OpenOptions},
    path::{Path, PathBuf},
    sync::{Arc, Condvar, Mutex},
    thread::JoinHandle,
    time::{SystemTime, UNIX_EPOCH},
};
pub const SLOTS: usize = 4;
const META: usize = 16 * 1024;
fn limit() -> u64 {
    (paperflow_edit::pdf_buffer_budget() + META + 12) as u64
}
const FILES: [[&str; 2]; SLOTS] = [
    ["recovery0.bin", "recovery0.backup.bin"],
    ["recovery1.bin", "recovery1.backup.bin"],
    ["recovery2.bin", "recovery2.backup.bin"],
    ["recovery3.bin", "recovery3.backup.bin"],
];
const LOCKS: [&str; SLOTS] = [
    "recovery0.lock",
    "recovery1.lock",
    "recovery2.lock",
    "recovery3.lock",
];
const PREFIX: [&str; SLOTS] = ["recovery0", "recovery1", "recovery2", "recovery3"];
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Packet {
    pub id: String,
    pub source: PathBuf,
    pub original: [u8; 32],
    pub hash: [u8; 32],
    pub revision: u64,
    pub bytes: Arc<[u8]>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub slot: usize,
    pub sequence: u64,
    pub id: String,
    pub hash: [u8; 32],
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    pub token: Token,
    pub source: PathBuf,
    pub bytes: usize,
}
#[derive(Clone, Default)]
pub struct Status {
    pub entries: Vec<Info>,
    pub notice: String,
    pub attention: bool,
    pub pending: bool,
    failures: HashMap<String, String>,
}
#[derive(Clone, Debug, PartialEq, Eq)]
struct Body(Option<Packet>);
pub fn hex(hash: [u8; 32]) -> String {
    hash.iter().map(|b| format!("{b:02X}")).collect()
}
fn hash(value: &Value) -> Result<[u8; 32], Error> {
    let s = value
        .as_str()
        .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .ok_or(Error::Invalid)?;
    let mut result = [0; 32];
    for (i, b) in result.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).map_err(|_| Error::Invalid)?;
    }
    Ok(result)
}
fn valid(p: &Packet) -> bool {
    !p.id.is_empty()
        && p.id.len() <= 96
        && p.id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() || b == b':' || b == b'-')
        && p.source.is_absolute()
        && p.source
            .to_str()
            .is_some_and(|s| !s.contains('\0') && s.len() <= 4096)
        && !p.bytes.is_empty()
        && p.bytes.len() <= paperflow_edit::pdf_buffer_budget()
        && p.bytes.starts_with(b"%PDF-")
        && digest(&p.bytes) == p.hash
}
fn encode(seq: u64, b: &Body) -> Result<Vec<u8>, Error> {
    if seq == 0 || b.0.as_ref().is_some_and(|p| !valid(p)) {
        return Err(Error::Invalid);
    }
    let row=b.0.as_ref().map(|p|json!({"id":p.id,"source":p.source.to_str(),"original":hex(p.original),"current":hex(p.hash),"revision":p.revision,"length":p.bytes.len()}));
    let mut metadata = json!({"version":1,"sequence":seq,"record":row});
    let checksum = digest(&serde_json::to_vec(&metadata).map_err(|_| Error::Invalid)?);
    metadata["seal"] = json!(hex(checksum));
    let meta = serde_json::to_vec(&metadata).map_err(|_| Error::Invalid)?;
    if meta.len() > META {
        return Err(Error::TooLarge);
    }
    let mut bytes = Vec::with_capacity(meta.len() + 12 + b.0.as_ref().map_or(0, |p| p.bytes.len()));
    bytes.extend_from_slice(b"PFLREC1\n");
    bytes.extend_from_slice(&(meta.len() as u32).to_le_bytes());
    bytes.extend(meta);
    if let Some(p) = &b.0 {
        bytes.extend_from_slice(&p.bytes);
    }
    Ok(bytes)
}
fn decode(bytes: &[u8]) -> Result<(u64, Body), Error> {
    if bytes.len() as u64 > limit() {
        return Err(Error::TooLarge);
    }
    // Only repair a truncated slot if it identifies itself as our own.
    // Unknown files at reserved paths must remain protected from replacement.
    if !bytes.starts_with(b"PFLREC") {
        return Err(Error::Io(std::io::ErrorKind::InvalidData.into()));
    }
    if !bytes.starts_with(b"PFLREC1\n") {
        return Err(Error::FutureVersion);
    }
    if bytes.len() < 12 {
        return Err(Error::Invalid);
    }
    let size = u32::from_le_bytes(bytes[8..12].try_into().unwrap()) as usize;
    if size > META || size > bytes.len() - 12 {
        return Err(Error::Invalid);
    }
    let mut v: Value = serde_json::from_slice(&bytes[12..12 + size]).map_err(|_| Error::Invalid)?;
    if v["version"].as_u64().ok_or(Error::Invalid)? != 1 {
        return Err(Error::FutureVersion);
    }
    let checksum = hash(&v["seal"])?;
    v.as_object_mut().ok_or(Error::Invalid)?.remove("seal");
    if digest(&serde_json::to_vec(&v).map_err(|_| Error::Invalid)?) != checksum {
        return Err(Error::Invalid);
    }
    let seq = v["sequence"]
        .as_u64()
        .filter(|n| *n > 0)
        .ok_or(Error::Invalid)?;
    let r = v.get("record").ok_or(Error::Invalid)?;
    if r.is_null() {
        if bytes.len() != 12 + size {
            return Err(Error::Invalid);
        }
        return Ok((seq, Body(None)));
    }
    let p = Packet {
        id: r["id"].as_str().ok_or(Error::Invalid)?.into(),
        source: PathBuf::from(r["source"].as_str().ok_or(Error::Invalid)?),
        original: hash(&r["original"])?,
        hash: hash(&r["current"])?,
        revision: r["revision"].as_u64().ok_or(Error::Invalid)?,
        bytes: Arc::from(&bytes[12 + size..]),
    };
    if r["length"].as_u64() != Some(p.bytes.len() as u64) || !valid(&p) {
        return Err(Error::Invalid);
    }
    Ok((seq, Body(Some(p))))
}
fn snapshots(directory: &Path, slot: usize) -> snapshot_store::Store {
    snapshot_store::Store {
        directory: directory.to_owned(),
        files: FILES[slot],
        lock: LOCKS[slot],
        prefix: PREFIX[slot],
        max_bytes: limit(),
    }
}
struct Slot {
    info: Option<Info>,
    free: bool,
    needs_marker: bool,
    protected: bool,
    damaged: bool,
}
fn inspect(directory: &Path, slot: usize) -> Slot {
    let slots = snapshots(directory, slot).slots(decode);
    let protected = slots.iter().any(|r| {
        matches!(
            r,
            Err(Error::FutureVersion | Error::TooLarge | Error::Io(_))
        )
    });
    let damaged = slots.iter().any(Result::is_err);
    let best = slots
        .iter()
        .filter_map(|s| s.as_ref().ok()?.as_ref())
        .max_by_key(|r| r.0);
    let info = best.and_then(|(seq, b)| {
        b.0.as_ref().map(|p| Info {
            token: Token {
                slot,
                sequence: *seq,
                id: p.id.clone(),
                hash: p.hash,
            },
            source: p.source.clone(),
            bytes: p.bytes.len(),
        })
    });
    let empty = slots.iter().all(|s| matches!(s, Ok(None)));
    let cleared = slots.iter().all(|s| matches!(s, Ok(Some((_, Body(None))))));
    // A single newest tombstone hides the previous record but cannot yet
    // survive loss of that tombstone. Do not reuse the slot until repaired.
    let needs_marker = !protected && !cleared && matches!(best, Some((_, Body(None))));
    let free = empty || cleared;
    Slot {
        info,
        free,
        needs_marker,
        protected,
        damaged,
    }
}
#[allow(
    dead_code,
    reason = "Diagnostic protocol lists all persisted slots; GUI uses owner-filtered status"
)]
pub fn list(directory: &Path) -> Vec<Info> {
    (0..SLOTS)
        .filter_map(|i| inspect(directory, i).info)
        .collect()
}
pub fn read_token(directory: &Path, token: &Token) -> Result<Packet, String> {
    if token.slot >= SLOTS {
        return Err("Неверный номер снимка.".into());
    }
    let rows = snapshots(directory, token.slot).slots(decode);
    let (seq, body) = rows
        .into_iter()
        .filter_map(Result::ok)
        .flatten()
        .max_by_key(|r| r.0)
        .ok_or("Снимок повреждён или недоступен.")?;
    let p = body.0.ok_or("Снимок уже завершён.")?;
    if seq != token.sequence || p.id != token.id || p.hash != token.hash {
        return Err("Снимок изменился. Откройте список заново.".into());
    }
    Ok(p)
}
fn message(e: Error) -> String {
    match e {
        Error::Busy => "Хранилище восстановления занято.".into(),
        Error::FutureVersion => "Версия снимков не поддерживается; запись защищена.".into(),
        Error::TooLarge => "Снимок превышает лимит; запись защищена.".into(),
        _ => "Не удалось записать или очистить снимок. Проверьте доступ и свободное место.".into(),
    }
}
struct Store {
    directory: PathBuf,
    _lock: File,
    slots: Vec<Slot>,
}
impl Store {
    fn open(directory: PathBuf) -> Result<Self, String> {
        fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(directory.join("recovery.lock"))
            .map_err(|e| e.to_string())?;
        lock.try_lock()
            .map_err(|_| "Восстановление занято другим экземпляром Digamma.".to_owned())?;
        let slots: Vec<Slot> = (0..SLOTS).map(|i| inspect(&directory, i)).collect();
        if slots.iter().any(|s| s.protected) {
            return Ok(Self {
                directory,
                _lock: lock,
                slots,
            });
        }
        // Only this store's own direct, regular staging files are eligible.
        let mut stages = 0;
        let mut scanned = 0;
        for item in fs::read_dir(&directory)
            .map_err(|e| e.to_string())?
            .take(97)
        {
            scanned += 1;
            if scanned > 96 {
                return Err(
                    "Папка снимков содержит слишком много файлов; запись приостановлена.".into(),
                );
            }
            let item = item.map_err(|e| e.to_string())?;
            let name = item.file_name();
            let Some(name) = name.to_str() else { continue };
            let owned = PREFIX.iter().any(|p| {
                name.strip_prefix(&format!(".{p}-"))
                    .and_then(|n| n.strip_suffix(".tmp"))
                    .is_some_and(|tail| {
                        let v = tail.split('-').collect::<Vec<_>>();
                        v.len() == 2
                            && v.iter()
                                .all(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
                    })
            });
            if owned && item.file_type().map_err(|e| e.to_string())?.is_file() {
                fs::remove_file(item.path()).map_err(|e| e.to_string())?;
                stages += 1;
            }
        }
        if stages >= 64 {
            return Err(
                "Слишком много временных снимков; перезапустите программу для завершения очистки."
                    .into(),
            );
        }
        Ok(Self {
            directory,
            _lock: lock,
            slots,
        })
    }
    fn protected(&self) -> bool {
        self.slots.iter().any(|s| s.protected)
    }
    fn needs_repair(&self) -> bool {
        self.slots.iter().any(|slot| slot.needs_marker)
    }
    fn capture(&mut self, p: Packet) -> Result<(), String> {
        if self.protected() {
            return Err(
                "Часть снимков недоступна или имеет другую версию; запись приостановлена.".into(),
            );
        }
        let index = self
            .slots
            .iter()
            .position(|s| s.info.as_ref().is_some_and(|i| i.token.id == p.id))
            .or_else(|| self.slots.iter().position(|s| s.free))
            .ok_or("Лимит восстановления: 4 документа. Восстановите или удалите прежние снимки.")?;
        snapshots(&self.directory, index)
            .save(&Body(Some(p)), decode, encode)
            .map_err(message)?;
        self.slots[index] = inspect(&self.directory, index);
        Ok(())
    }
    fn retire(&mut self, id: &str, token: Option<&Token>) -> Result<(), String> {
        let Some(i) = self
            .slots
            .iter()
            .position(|s| s.info.as_ref().is_some_and(|info| info.token.id == id))
        else {
            if token.is_some() {
                return Err("Снимок изменился; очистка отменена.".into());
            }
            // A retry after only the first marker no longer has a live entry.
            return if self.needs_repair() {
                self.refresh()
            } else {
                Ok(())
            };
        };
        if self.protected() {
            return Err("Очистка снимков приостановлена: данные защищены.".into());
        }
        self.slots[i] = inspect(&self.directory, i);
        if self.slots[i].protected || self.slots[i].info.as_ref().is_none_or(|r| r.token.id != id) {
            return Err("Снимок изменился; очистка отменена.".into());
        }
        if token.is_some_and(|t| self.slots[i].info.as_ref().map(|r| &r.token) != Some(t)) {
            return Err("Снимок изменился; очистка отменена.".into());
        }
        self.write_markers(i, 2)
    }
    fn write_markers(&mut self, i: usize, count: usize) -> Result<(), String> {
        let store = snapshots(&self.directory, i);
        let result = (0..count).try_for_each(|_| store.save(&Body(None), decode, encode));
        // Reinspect even on error: the first of two writes may have committed.
        self.slots[i] = inspect(&self.directory, i);
        result.map_err(message)?;
        if !self.slots[i].free {
            return Err("Не удалось подтвердить очистку снимка.".into());
        }
        Ok(())
    }
    fn refresh(&mut self) -> Result<(), String> {
        self.slots = (0..SLOTS).map(|i| inspect(&self.directory, i)).collect();
        if self.protected() {
            return Err(
                "Часть снимков недоступна или имеет другую версию; запись защищена.".into(),
            );
        }
        for i in 0..SLOTS {
            if self.slots[i].needs_marker {
                self.write_markers(i, 1)?;
            }
        }
        Ok(())
    }
}
enum Job {
    Capture(Packet),
    Retire(String),
    Clear(Token),
    Refresh,
}
#[derive(Default)]
struct Queue {
    order: VecDeque<String>,
    jobs: HashMap<String, Job>,
    stop: bool,
}
struct Shared {
    queue: Mutex<Queue>,
    wake: Condvar,
    status: Mutex<Status>,
    run: String,
}
#[derive(Clone)]
pub struct Sink(Arc<Shared>);
impl Sink {
    pub fn status(&self) -> Status {
        self.0.status.lock().unwrap().clone()
    }
    /// A checkpoint that never reached the queue must still be visible.
    pub fn fail(&self, key: Key, reason: &str) {
        let id = self.owner(key);
        let mut state = self.0.status.lock().unwrap();
        state.attention = true;
        state.notice = format!("Резервный снимок не создан: {reason}. Сохраните копию PDF.");
        if state.failures.len() < 64 || state.failures.contains_key(&id) {
            let notice = state.notice.clone();
            state.failures.insert(id, notice);
        }
    }
    pub fn owner(&self, key: Key) -> String {
        format!("{}:{:x}:{:x}", self.0.run, key.session, key.incarnation)
    }
    fn enqueue(&self, id: String, job: Job) {
        let mut q = self.0.queue.lock().unwrap();
        let captures = q
            .jobs
            .values()
            .filter(|j| matches!(j, Job::Capture(_)))
            .count();
        if !q.jobs.contains_key(&id)
            && (q.jobs.len() >= 64 || (matches!(&job, Job::Capture(_)) && captures >= SLOTS))
        {
            let mut s = self.0.status.lock().unwrap();
            s.attention = true;
            s.notice =
                "Очередь восстановления заполнена; последняя версия ещё не сохранена.".into();
            if s.failures.len() < 64 {
                let notice = s.notice.clone();
                s.failures.insert(id, notice);
            }
            return;
        }
        if q.stop {
            return;
        }
        if !q.jobs.contains_key(&id) {
            q.order.push_back(id.clone());
        }
        q.jobs.insert(id, job);
        self.0.status.lock().unwrap().pending = true;
        self.0.wake.notify_one();
    }
    pub fn capture(
        &self,
        key: Key,
        source: PathBuf,
        original: [u8; 32],
        hash: [u8; 32],
        bytes: Arc<[u8]>,
    ) {
        let id = self.owner(key);
        self.enqueue(
            id.clone(),
            Job::Capture(Packet {
                id,
                source,
                original,
                hash,
                revision: key.revision,
                bytes,
            }),
        );
    }
    pub fn retire(&self, key: Key) {
        let id = self.owner(key);
        self.enqueue(id.clone(), Job::Retire(id));
    }
    pub fn clear(&self, token: Token) {
        self.enqueue(token.id.clone(), Job::Clear(token));
    }
    pub fn refresh(&self) {
        self.enqueue("refresh".into(), Job::Refresh);
    }
}
pub struct Runtime {
    pub sink: Sink,
    worker: Option<JoinHandle<()>>,
}
impl Runtime {
    pub fn disabled() -> Self {
        Self {
            sink: Sink(Arc::new(Shared {
                queue: Mutex::new(Queue {
                    stop: true,
                    ..Queue::default()
                }),
                wake: Condvar::new(),
                status: Mutex::new(Status {
                    notice: "В диагностической сборке резервные снимки отключены.".into(),
                    ..Status::default()
                }),
                run: String::new(),
            })),
            worker: None,
        }
    }
    pub fn start(directory: Result<PathBuf, String>) -> Self {
        let run = format!(
            "{:x}-{:x}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos(),
            std::process::id()
        );
        let store = directory.and_then(Store::open);
        let resume_clear = store
            .as_ref()
            .is_ok_and(|s| !s.protected() && s.needs_repair());
        let status = match &store {
            Ok(s) => Status {
                entries: s.slots.iter().filter_map(|r| r.info.clone()).collect(),
                notice: if s.slots.iter().any(|s| s.damaged) {
                    "Часть снимков повреждена или защищена. Доступны исправные копии."
                } else {
                    "Подтверждённые PDF-правки сохраняются для восстановления."
                }
                .into(),
                attention: s.slots.iter().any(|s| s.damaged),
                pending: false,
                ..Status::default()
            },
            Err(e) => Status {
                notice: e.clone(),
                attention: true,
                ..Status::default()
            },
        };
        let sink = Sink(Arc::new(Shared {
            queue: Mutex::new(Queue::default()),
            wake: Condvar::new(),
            status: Mutex::new(status),
            run,
        }));
        let shared = sink.clone();
        let worker = store.ok().and_then(|mut store| {
            std::thread::Builder::new()
                .name("paperflow-recovery".into())
                .spawn(move || {
                    loop {
                        let mut queue = shared.0.queue.lock().unwrap();
                        while queue.order.is_empty() && !queue.stop {
                            queue = shared.0.wake.wait(queue).unwrap();
                        }
                        let Some(id) = queue.order.pop_front() else {
                            break;
                        };
                        let job = queue.jobs.remove(&id).unwrap();
                        drop(queue);
                        let capture = matches!(&job, Job::Capture(_));
                        let refreshing=matches!(&job,Job::Refresh);
                        let result = match job {
                            Job::Capture(p) => store.capture(p),
                            Job::Retire(id) => store.retire(&id, None),
                            Job::Clear(t) => store.retire(&t.id, Some(&t)),
                            Job::Refresh=>store.refresh(),
                        };
                        let queue = shared.0.queue.lock().unwrap();
                        let pending = !queue.jobs.is_empty();
                        let mut state = shared.0.status.lock().unwrap();
                        state.pending = pending;
                        state.entries = store
                            .slots
                            .iter()
                            .filter_map(|r| r.info.clone())
                            .filter(|r| !r.token.id.starts_with(&format!("{}:", shared.0.run)))
                            .collect();
                        match result {
                            Ok(()) => {
                                if refreshing{state.failures.clear();}
                                state.failures.remove(&id);
                                state.notice = if capture {
                                    "Подтверждённая PDF-версия сохранена для восстановления."
                                } else {
                                    "Обработка резервных снимков завершена."
                                }
                                .into();
                            }
                            Err(e) => {
                                if state.failures.len() < 64 || state.failures.contains_key(&id) {
                                    state.failures.insert(id, e.clone());
                                }
                                state.notice = e;
                            }
                        }
                        state.attention =
                            !state.failures.is_empty() || store.slots.iter().any(|s| s.damaged);
                        if let Some(error) = state.failures.values().next() {
                            state.notice = error.clone();
                        }else if state.attention {
                            state.notice="Часть снимков повреждена, недоступна или имеет другую версию. Доступны исправные копии; защищённые данные не изменяются.".into();
                        }
                    }
                })
                .ok()
        });
        if worker.is_none() {
            sink.0.queue.lock().unwrap().stop = true;
            let mut state = sink.0.status.lock().unwrap();
            state.attention = true;
            state.notice = format!(
                "Восстановление недоступно. {} Сохраните PDF вручную. После устранения причины перезапустите Digamma.",
                state.notice
            );
        } else if resume_clear {
            sink.refresh();
        }
        Self { sink, worker }
    }
    pub fn directory() -> Result<PathBuf, String> {
        crate::settings::Store::system()
            .map(|s| s.directory.join("recovery-v1"))
            .map_err(|_| "Папка восстановления недоступна.".into())
    }
    pub fn finish(&mut self) {
        self.sink.0.queue.lock().unwrap().stop = true;
        self.sink.0.wake.notify_one();
        if let Some(w) = self.worker.take() {
            let _ = w.join();
        }
    }
}
impl Drop for Runtime {
    fn drop(&mut self) {
        self.finish();
    }
}
