//! Local UI preferences, independent of reading positions and document contents.
use crate::{AppWindow, RecentFile, settings::Error, snapshot_store::Store};
use serde_json::{Value, json};
use slint::{ModelRc, VecModel};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::mpsc,
    thread,
};

const LIMIT: usize = 32;
const MAX_AUTHORS: usize = 128;

#[derive(Default, Clone, PartialEq)]
struct Data {
    recent: Vec<String>,
    desk: DeskData,
    notes_root: Option<PathBuf>,
    colors: BTreeMap<String, usize>,
}
impl Data {
    fn touch(&mut self, path: &Path) {
        let Ok(path) = std::path::absolute(path) else {
            return;
        };
        let Some(path) = path.to_str().filter(|s| s.len() <= 4096) else {
            return;
        };
        self.recent.retain(|p| !same_path(p, path));
        self.recent.insert(0, path.to_owned());
        self.recent.truncate(LIMIT);
    }
    fn assign(&mut self, name: &str, index: usize) {
        let name = name.trim();
        if name.is_empty() || name.len() > 1024 || index >= 6 {
            return;
        }
        if self.colors.len() >= MAX_AUTHORS && !self.colors.contains_key(name) {
            self.colors.pop_first();
        }
        self.colors.insert(name.to_owned(), index);
    }
}
fn same_path(a: &str, b: &str) -> bool {
    if cfg!(windows) {
        a.eq_ignore_ascii_case(b)
    } else {
        a == b
    }
}
fn encode(sequence: u64, data: &Data) -> Result<Vec<u8>, Error> {
    serde_json::to_vec(
        &json!({"version":1,"sequence":sequence,"recent":data.recent,"colors":data.colors,"notes_root":data.notes_root,"desk":data.desk}),
    )
    .map_err(|_| Error::Invalid)
}
fn decode(bytes: &[u8]) -> Result<(u64, Data), Error> {
    let v: Value = serde_json::from_slice(bytes).map_err(|_| Error::Invalid)?;
    match v["version"].as_u64() {
        Some(1) => (),
        Some(2..) => return Err(Error::FutureVersion),
        _ => return Err(Error::Invalid),
    }
    let sequence = v["sequence"].as_u64().ok_or(Error::Invalid)?;
    let data = Data {
        desk: v
            .get("desk")
            .map(|d| serde_json::from_value(d.clone()))
            .transpose()
            .map_err(|_| Error::Invalid)?
            .unwrap_or_default(),
        notes_root: v["notes_root"]
            .as_str()
            .filter(|s| !s.contains('\0'))
            .map(PathBuf::from)
            .filter(|p| p.is_absolute()),
        recent: serde_json::from_value(v["recent"].clone()).map_err(|_| Error::Invalid)?,
        colors: serde_json::from_value(v["colors"].clone()).map_err(|_| Error::Invalid)?,
    };
    if data.recent.len() > LIMIT
        || data.colors.len() > MAX_AUTHORS
        || data.recent.iter().any(|s| {
            s.len() > 4096 || !Path::new(s).is_absolute() || !crate::is_document_path(Path::new(s))
        })
        || data
            .colors
            .iter()
            .any(|(s, i)| s.trim().is_empty() || s.len() > 1024 || *i >= 6)
    {
        return Err(Error::Invalid);
    }
    Ok((sequence, data))
}

// Only the UI thread reads the cache. Disk writes run in order off the event loop.
thread_local! {
    static DATA:RefCell<Data>=RefCell::default();
    static SAVE:RefCell<Option<mpsc::Sender<(Data,bool)>>>=const {RefCell::new(None)};
}
pub struct Writer(Option<thread::JoinHandle<()>>);
impl Drop for Writer {
    fn drop(&mut self) {
        SAVE.with_borrow_mut(|s| *s = None);
        if let Some(t) = self.0.take() {
            let _ = t.join();
        }
    }
}
pub fn start(enabled: bool) -> Writer {
    if !enabled {
        return Writer(None);
    }
    let Ok(system) = crate::settings::Store::system() else {
        return Writer(None);
    };
    let store = Store {
        directory: system.directory,
        files: ["library.json", "library.backup.json"],
        lock: "library.lock",
        prefix: "library",
        max_bytes: 1024 * 1024,
    };
    if let Some((_, data)) = store
        .slots(decode)
        .into_iter()
        .flatten()
        .flatten()
        .max_by_key(|r| r.0)
    {
        DATA.with_borrow_mut(|d| *d = data);
    }
    let (tx, rx) = mpsc::channel::<(Data, bool)>();
    let writer = thread::Builder::new()
        .name("paperflow-library".into())
        .spawn(move || {
            while let Ok((data, forget)) = rx.recv() {
                // On removal also update the fallback slot so deleted paths don't come back.
                for _ in 0..if forget { 2 } else { 1 } {
                    if let Err(e) = store.save(&data, decode, encode) {
                        eprintln!("Paperflow library: {}", e.message());
                        break;
                    }
                }
            }
        })
        .ok();
    SAVE.with_borrow_mut(|s| *s = Some(tx));
    Writer(writer)
}
fn change(forget: bool, f: impl FnOnce(&mut Data)) {
    DATA.with_borrow_mut(|d| {
        let old = d.clone();
        f(d);
        if old != *d {
            SAVE.with_borrow(|slot| {
                if let Some(tx) = slot {
                    let _ = tx.send((d.clone(), forget));
                }
            });
        }
    })
}
#[derive(Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct DeskData {
    pub icons: BTreeMap<String, String>,
    pub tags: BTreeMap<String, usize>,
    pub templates: BTreeMap<String, String>,
    pub papers: BTreeMap<String, Paper>,
    pub format: Option<Vec<String>>,
    pub bars: BTreeMap<String, Vec<String>>,
}

#[derive(Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Paper {
    pub title: String,
    pub author: String,
    pub year: String,
    pub doi: String,
    pub note: Option<PathBuf>,
}

pub(crate) fn desk<T>(f: impl FnOnce(&DeskData) -> T) -> T {
    DATA.with_borrow(|d| f(&d.desk))
}

pub(crate) fn edit_desk(f: impl FnOnce(&mut DeskData)) -> Result<(), String> {
    let mut next = desk(Clone::clone);
    f(&mut next);
    if serde_json::to_vec(&next).map_or(true, |v| v.len() > 640 * 1024) {
        return Err("Профиль заполнен. Уменьшите число записей или размер шаблона.".into());
    }
    change(false, |d| d.desk = next);
    Ok(())
}

pub fn notes_root() -> Option<PathBuf> {
    DATA.with_borrow(|d| d.notes_root.clone())
}
pub fn set_notes_root(root: Option<PathBuf>) {
    change(root.is_none(), |d| d.notes_root = root);
}
pub fn remember(path: &Path) {
    change(false, |data| data.touch(path));
}
pub fn author(name: &str) -> Option<usize> {
    DATA.with_borrow(|d| d.colors.get(name.trim()).copied())
}
pub fn assign(name: &str, index: usize) {
    change(false, |data| data.assign(name, index));
}
pub fn show(ui: &AppWindow) {
    let files = DATA.with_borrow(|d| {
        d.recent
            .iter()
            .map(|p| {
                let path = Path::new(p);
                RecentFile {
                    title: path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .as_ref()
                        .into(),
                    path: p.as_str().into(),
                }
            })
            .collect::<Vec<_>>()
    });
    ui.set_recent_files(ModelRc::new(VecModel::from(files)));
    ui.set_recent_error("".into());
    ui.set_recent_open(true);
}
pub fn forget(path: &str) {
    change(true, |d| d.recent.retain(|p| !path.is_empty() && p != path))
}
pub fn lookup(path: &str) -> Option<PathBuf> {
    DATA.with_borrow(|d| d.recent.iter().find(|p| *p == path).map(PathBuf::from))
}
