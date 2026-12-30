//! Local UI preferences and an optional folder-backed library. The profile keeps
//! the last selected folder, never a copy of that folder's document index.
use crate::{AppWindow, RecentFile, settings::Error, snapshot_store::Store};
use serde_json::{Value, json};
use slint::{ModelRc, VecModel};
use std::{
    cell::RefCell,
    collections::BTreeMap,
    path::{Path, PathBuf},
};

pub(crate) fn hidden(root: &Path, p: &Path) -> bool {
    p.strip_prefix(root).map_or(true, |tail| {
        tail.iter().any(|n| {
            n.to_string_lossy().starts_with('.')
                || matches!(n.to_str(), Some("target" | "node_modules"))
        })
    })
}

const LIMIT: usize = 32;
const MAX_AUTHORS: usize = 128;
mod vault;
mod writer;
pub(crate) use vault::{binding_warning, close_vault, open_vault, vault_root, vault_warning};
pub(crate) use writer::{confirm_exit, retry, start};

#[derive(Default, Clone, PartialEq)]
struct Data {
    recent: Vec<String>,
    desk: DeskData,
    notes_root: Option<PathBuf>,
    vault: Option<PathBuf>,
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
        crate::win_path::display_path(Path::new(a))
            .eq_ignore_ascii_case(&crate::win_path::display_path(Path::new(b)))
    } else {
        a == b
    }
}
fn encode(sequence: u64, data: &Data) -> Result<Vec<u8>, Error> {
    serde_json::to_vec(
        &json!({"version":1,"sequence":sequence,"recent":data.recent,"colors":data.colors,
            "notes_root":data.notes_root,"vault":data.vault,"desk":data.desk}),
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
    let mut data = Data {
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
        vault: v["vault"]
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
    // Keep the most recent, original path for I/O, even for long Windows paths.
    let mut unique = Vec::<String>::new();
    for path in data.recent {
        if !unique.iter().any(|other| same_path(other, &path)) {
            unique.push(path);
        }
    }
    data.recent = unique;
    Ok((sequence, data))
}

// Only the UI thread reads the cache. Disk writes run in order off the event loop.
thread_local! {
    static DATA:RefCell<Data>=RefCell::default();
}
fn change(forget: bool, f: impl FnOnce(&mut Data)) {
    DATA.with_borrow_mut(|d| {
        let old = d.clone();
        f(d);
        if old != *d {
            writer::queue(d, forget);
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
    #[serde(skip_serializing_if = "String::is_empty")]
    pub import_id: String,
    pub author: String,
    pub year: String,
    pub doi: String,
    pub note: Option<PathBuf>,
    #[serde(skip_serializing_if = "Mechanics::is_empty")]
    pub mechanics: Mechanics,
}

#[derive(Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Mechanics {
    pub citekey: String,
    pub journal: String,
    pub materials: String,
    pub models: String,
    pub methods: String,
    pub regime: String,
    pub compact: bool,
}

impl Mechanics {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

pub(crate) fn desk<T>(f: impl FnOnce(&DeskData) -> T) -> T {
    vault::read(f)
}

pub(crate) fn edit_desk(f: impl FnOnce(&mut DeskData)) -> Result<(), String> {
    prepare_desk(f)?()
}

/// Validate and stage the binding before writing a related file. Dropping the
/// closure on a failed note save leaves the previous index intact.
pub(crate) fn prepare_desk(
    f: impl FnOnce(&mut DeskData),
) -> Result<impl FnOnce() -> Result<(), String>, String> {
    let mut next = desk(Clone::clone);
    f(&mut next);
    let staged = vault::stage(&next)?;
    if staged.is_none() && serde_json::to_vec(&next).map_or(true, |v| v.len() > 640 * 1024) {
        return Err("Профиль заполнен. Уменьшите число записей или размер шаблона.".into());
    }
    Ok(move || match staged {
        Some(write) => write.commit(next),
        None if vault_root().is_none() => {
            change(false, |d| d.desk = next);
            Ok(())
        }
        None => Err("Другая библиотека уже открыта. Повторите действие.".into()),
    })
}

pub fn notes_root() -> Option<PathBuf> {
    vault_root().or_else(markdown_root)
}
pub(crate) fn markdown_root() -> Option<PathBuf> {
    DATA.with_borrow(|d| d.notes_root.clone())
}
pub fn set_notes_root(root: Option<PathBuf>) {
    change(root.is_none(), |d| d.notes_root = root);
}
pub fn remember(path: &Path) {
    change(false, |data| data.touch(path));
}
pub(crate) fn moved(from: &Path, to: &Path) {
    let (Some(from), Some(to)) = (from.to_str(), to.to_str()) else {
        return;
    };
    change(true, |data| {
        if !data.recent.iter().any(|path| same_path(path, from)) {
            return;
        }
        let mut found = false;
        data.recent.retain_mut(|path| {
            if same_path(path, from) || same_path(path, to) {
                if found || to.len() > 4096 || !crate::is_document_path(Path::new(to)) {
                    return false;
                }
                found = true;
                *path = to.to_owned();
            }
            true
        });
    });
}
pub fn author(name: &str) -> Option<usize> {
    DATA.with_borrow(|d| d.colors.get(name.trim()).copied())
}
pub fn assign(name: &str, index: usize) {
    change(false, |data| data.assign(name, index));
}
/// Recent files may be offline. Never open a document just to choose its glyph.
pub(crate) fn document_icon(path: &Path) -> crate::DocumentIcon {
    use crate::DocumentIcon;
    match path.extension().and_then(|v| v.to_str()) {
        Some(s) if s.eq_ignore_ascii_case("pdf") => DocumentIcon::Pdf,
        Some(s) if s.eq_ignore_ascii_case("djv") || s.eq_ignore_ascii_case("djvu") => {
            DocumentIcon::Djvu
        }
        _ if crate::markdown::supported(path) => DocumentIcon::Markdown,
        _ => DocumentIcon::Other,
    }
}

pub fn show(ui: &AppWindow) {
    let files = DATA.with_borrow(|d| {
        d.recent
            .iter()
            .map(|p| {
                let path = Path::new(p);
                RecentFile {
                    kind: document_icon(path),
                    title: path
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .as_ref()
                        .into(),
                    path: p.as_str().into(),
                    display_path: crate::win_path::display_path(path).into(),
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
