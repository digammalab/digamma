//! The selected collection owns its index. All stored document and folder keys
//! are relative to its root, while the editor continues to use canonical paths.
use super::{DATA, DeskData, Error, Paper, Store, change};
use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    io::{ErrorKind, Read, Write},
    path::{Component, Path, PathBuf},
};
use tempfile::NamedTempFile;

const DIRECTORY: &str = ".digammalib";
const INDEX_LIMIT: u64 = 16 * 1024 * 1024;
const INVALID: &str = "Повреждён индекс .digammalib. Проверьте файлы библиотеки.";
const OUTSIDE: &str = "Документы и папки библиотеки должны находиться внутри её корневой папки.";
const ACCESS: &str = "Нет доступа к .digammalib. Проверьте папку и права записи.";
const CHANGED: &str = "Библиотека изменилась. Откройте её заново и повторите действие.";

struct Vault {
    root: PathBuf,
    sequence: u64,
    desk: DeskData,
    warning: String,
}

#[derive(Default)]
enum Connection {
    #[default]
    Closed,
    Active(Box<Vault>),
    Unavailable(String),
}

thread_local! {
    static CURRENT: RefCell<Connection> = const { RefCell::new(Connection::Closed) };
}

pub(crate) fn vault_root() -> Option<PathBuf> {
    CURRENT.with_borrow(|slot| match slot {
        Connection::Active(v) => Some(v.root.clone()),
        _ => None,
    })
}

pub(crate) fn vault_warning() -> String {
    CURRENT.with_borrow(|slot| match slot {
        Connection::Active(v) => v.warning.clone(),
        Connection::Unavailable(message) => message.clone(),
        Connection::Closed => String::new(),
    })
}

pub(crate) fn binding_warning(message: &str) {
    CURRENT.with_borrow_mut(|slot| {
        if let Connection::Active(vault) = slot {
            vault.warning = message.into();
        }
    });
}

pub(super) fn read<T>(f: impl FnOnce(&DeskData) -> T) -> T {
    CURRENT.with_borrow(|slot| match slot {
        Connection::Active(v) => f(&v.desk),
        Connection::Closed => DATA.with_borrow(|d| f(&d.desk)),
        Connection::Unavailable(_) => f(&DeskData::default()),
    })
}

pub(super) fn restore(root: Option<&Path>) {
    // At startup a missing directory can mean an unplugged drive or a moved
    // folder. Never initialize a fresh index there without an explicit request.
    let slot = match root.map(|path| Vault::load(path, false)) {
        Some(Ok(vault)) => Connection::Active(Box::new(vault)),
        Some(Err(message)) => Connection::Unavailable(message),
        None => Connection::Closed,
    };
    CURRENT.with_borrow_mut(|current| *current = slot);
}

pub(crate) fn open_vault(root: &Path) -> Result<(), String> {
    let vault = Vault::load(root, true)?;
    change(false, |d| d.vault = Some(vault.root.clone()));
    CURRENT.with_borrow_mut(|slot| *slot = Connection::Active(Box::new(vault)));
    Ok(())
}

pub(crate) fn close_vault() {
    restore(None);
    change(true, |d| d.vault = None);
}

// Windows junctions (and other directory reparse points) can escape a folder
// even when DirEntry::file_type does not report a symlink.
fn linked(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        meta.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        meta.is_symlink()
    }
}

fn index_store(root: &Path, create: bool) -> Result<Store, String> {
    let directory = root.join(DIRECTORY);
    if create && !directory.try_exists().map_err(|_| ACCESS)? {
        fs::create_dir(&directory).map_err(|_| ACCESS)?;
    }
    for dir in [root, &directory] {
        let meta = dir.symlink_metadata().map_err(|_| ACCESS)?;
        if !meta.is_dir() || linked(&meta) {
            return Err(ACCESS.into());
        }
    }
    let store = Store {
        directory,
        files: ["index.json", "index.backup.json"],
        lock: "index.lock",
        prefix: "index",
        max_bytes: INDEX_LIMIT,
    };
    for name in store.files.into_iter().chain([store.lock]) {
        match store.directory.join(name).symlink_metadata() {
            Ok(meta) if !meta.is_file() || linked(&meta) => return Err(ACCESS.into()),
            Err(e) if e.kind() != ErrorKind::NotFound => return Err(ACCESS.into()),
            _ => {}
        }
    }
    Ok(store)
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Index {
    format: String,
    version: u32,
    sequence: u64,
    desk: DeskData,
}

fn decode(bytes: &[u8]) -> Result<(u64, DeskData), Error> {
    if bytes.len() as u64 > INDEX_LIMIT {
        return Err(Error::TooLarge);
    }
    let index: Index = serde_json::from_slice(bytes).map_err(|_| Error::Invalid)?;
    if index.format != "Digamma" || index.sequence == 0 || index.version == 0 {
        return Err(Error::Invalid);
    }
    if index.version > 1 {
        return Err(Error::FutureVersion);
    }
    Ok((index.sequence, index.desk))
}

fn latest(store: &Store) -> Result<(u64, DeskData, PathBuf), String> {
    let mut best = (0, DeskData::default(), store.directory.join(store.files[0]));
    for (i, slot) in store.slots(decode).into_iter().enumerate() {
        let Some((seq, data)) = slot.map_err(|error| match error {
            Error::TooLarge => "Индекс библиотеки превышает 16 МиБ.",
            Error::FutureVersion => "Индекс создан более новой версией Digamma.",
            Error::Io(_) => ACCESS,
            _ => INVALID,
        })?
        else {
            continue;
        };
        if seq == best.0 {
            return Err(INVALID.into());
        }
        if seq > best.0 {
            best = (seq, data, store.directory.join(store.files[1 - i]));
        }
    }
    Ok(best)
}

// Validate each component, including existing parents of a missing leaf.
// The same check applies to user-selected files and to an index from disk.
fn map_paths(root: &Path, mut desk: DeskData, load: bool) -> Result<DeskData, String> {
    let mut checked = BTreeSet::new();
    let mut convert = |path: &Path| -> Result<PathBuf, String> {
        let relative = if load {
            path
        } else {
            path.strip_prefix(root).map_err(|_| OUTSIDE)?
        };
        let mut absolute = root.to_owned();
        let mut keys = Vec::new();
        for part in relative.components() {
            if part == Component::CurDir && relative == Path::new(".") {
                continue;
            }
            let Component::Normal(name) = part else {
                return Err(OUTSIDE.into());
            };
            let name = name.to_str().ok_or(OUTSIDE)?;
            if name.eq_ignore_ascii_case(DIRECTORY)
                || name.ends_with([' ', '.'])
                || name.contains([':', '\0', '\\'])
            {
                return Err(OUTSIDE.into());
            }
            absolute.push(name);
            if checked.insert(absolute.clone()) {
                match absolute.symlink_metadata() {
                    Ok(meta) if linked(&meta) => return Err(OUTSIDE.into()),
                    Err(e) if e.kind() != ErrorKind::NotFound => return Err(ACCESS.into()),
                    _ => {}
                }
            }
            keys.push(name);
        }
        Ok(if load {
            absolute
        } else if keys.is_empty() {
            PathBuf::from(".")
        } else {
            PathBuf::from(keys.join("/"))
        })
    };
    for (key, mut paper) in std::mem::take(&mut desk.papers) {
        let path = convert(Path::new(&key))?;
        if !crate::is_document_path(&path) || crate::markdown::supported(&path) {
            return Err(INVALID.into());
        }
        if let Some(note) = &mut paper.note {
            *note = convert(note)?;
            if !crate::markdown::supported(note) {
                return Err(INVALID.into());
            }
        }
        if desk
            .papers
            .insert(path.to_string_lossy().into_owned(), paper)
            .is_some()
        {
            return Err(INVALID.into());
        }
    }
    for (key, icon) in std::mem::take(&mut desk.icons) {
        let key = convert(Path::new(&key))?.to_string_lossy().into_owned();
        if desk.icons.insert(key, icon).is_some() {
            return Err(INVALID.into());
        }
    }
    for (key, bar) in std::mem::take(&mut desk.bars) {
        let key = if matches!(key.as_str(), "edit" | "article" | "default") {
            key
        } else if load {
            let path = key.strip_prefix("folder:").ok_or(INVALID)?;
            convert(Path::new(path))?.to_string_lossy().into_owned()
        } else {
            format!("folder:{}", convert(Path::new(&key))?.display())
        };
        if desk.bars.insert(key, bar).is_some() {
            return Err(INVALID.into());
        }
    }
    Ok(desk)
}

impl Vault {
    fn load(root: &Path, create: bool) -> Result<Self, String> {
        let root = root
            .canonicalize()
            .map_err(|_| "Папка библиотеки недоступна. Проверьте путь к ней.")?;
        if root
            .components()
            .any(|part| part.as_os_str().eq_ignore_ascii_case(DIRECTORY))
        {
            return Err("Выберите корневую папку библиотеки вне .digammalib.".into());
        }
        let store = index_store(&root, create)?;
        let (sequence, data, _) = latest(&store)?;
        if sequence == 0 && !create {
            return Err("Индекс библиотеки не найден. Проверьте папку .digammalib.".into());
        }
        let desk = map_paths(&root, data, true)?;
        let mut next = desk.clone();
        let warning = scan(&root, &mut next, sequence == 0)?;
        let mut vault = Self {
            root,
            sequence,
            desk,
            warning,
        };
        if sequence == 0 || next.papers.len() != vault.desk.papers.len() {
            let staged = vault.prepare(&next)?;
            vault.sequence = staged.publish()?;
            vault.desk = next;
        }
        Ok(vault)
    }

    fn prepare(&self, next: &DeskData) -> Result<Staged, String> {
        let store = index_store(&self.root, false)?;
        let lock = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(store.directory.join(store.lock))
            .map_err(|_| ACCESS)?;
        lock.try_lock()
            .map_err(|_| "Библиотека занята. Повторите сохранение.")?;
        let (sequence, disk, target) = latest(&store)?;
        if sequence != self.sequence || disk != map_paths(&self.root, self.desk.clone(), false)? {
            return Err(CHANGED.into());
        }
        let index = Index {
            sequence: sequence.checked_add(1).ok_or(INVALID)?,
            format: "Digamma".into(),
            version: 1,
            desk: map_paths(&self.root, next.clone(), false)?,
        };
        let bytes = serde_json::to_vec(&index).map_err(|_| INVALID)?;
        if bytes.len() as u64 > store.max_bytes {
            return Err("Индекс библиотеки превышает 16 МиБ.".into());
        }
        let mut file = NamedTempFile::new_in(&store.directory).map_err(|_| ACCESS)?;
        file.write_all(&bytes)
            .and_then(|_| file.as_file().sync_all())
            .map_err(|_| ACCESS)?;
        Ok(Staged {
            root: self.root.clone(),
            sequence: index.sequence,
            target,
            file,
            _lock: lock,
        })
    }
}

/// Keep the writer lock and temporary file until the note has been saved.
/// On any earlier error NamedTempFile discards the uncommitted metadata.
pub(super) struct Staged {
    root: PathBuf,
    sequence: u64,
    target: PathBuf,
    file: NamedTempFile,
    _lock: File,
}

impl Staged {
    fn publish(self) -> Result<u64, String> {
        self.file.persist(self.target).map_err(|_| ACCESS)?;
        Ok(self.sequence)
    }

    pub(super) fn commit(self, desk: DeskData) -> Result<(), String> {
        CURRENT.with_borrow_mut(|slot| {
            let Connection::Active(vault) = slot else {
                return Err(CHANGED.into());
            };
            if self.root != vault.root || self.sequence - 1 != vault.sequence {
                return Err(CHANGED.into());
            }
            vault.sequence = self.publish()?;
            vault.desk = desk;
            Ok(())
        })
    }
}

pub(super) fn stage(next: &DeskData) -> Result<Option<Staged>, String> {
    CURRENT.with_borrow(|slot| match slot {
        Connection::Closed => Ok(None),
        Connection::Unavailable(message) => Err(message.clone()),
        Connection::Active(vault) => vault.prepare(next).map(Some),
    })
}

fn collect(root: &Path) -> (BTreeSet<PathBuf>, bool) {
    let mut files = BTreeSet::new();
    let mut dirs = vec![root.to_owned()];
    let mut complete = true;
    let mut left = 50_000;
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = dir.read_dir() else {
            complete = false;
            continue;
        };
        for entry in entries {
            if left == 0 {
                return (files, false);
            }
            left -= 1;
            let Ok(entry) = entry else {
                complete = false;
                continue;
            };
            let name = entry.file_name();
            if name.to_string_lossy().starts_with('.') {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                complete = false;
                continue;
            };
            if linked(&meta) {
                continue;
            }
            if meta.is_dir() {
                if !matches!(name.to_str(), Some("node_modules" | "target")) {
                    dirs.push(entry.path());
                }
            } else if meta.is_file() && crate::is_document_path(&entry.path()) {
                files.insert(entry.path());
            }
        }
    }
    (files, complete)
}

// Read only the flat source field emitted by Digamma. Paths in a Markdown
// file must never direct this scan to open files outside the selected folder.
fn agrees(note: &Path, book: &Path) -> bool {
    let Ok(file) = File::open(note) else {
        return false;
    };
    let mut bytes = Vec::new();
    if file.take(8192).read_to_end(&mut bytes).is_err() {
        return false;
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.trim_start_matches('\u{feff}').lines();
    if lines.next() != Some("---") {
        return true;
    }
    for line in lines.take_while(|line| *line != "---") {
        if let Some(value) = line
            .strip_prefix("pdf_path:")
            .or_else(|| line.strip_prefix("djvu_path:"))
            && let Ok(path) = serde_json::from_str::<String>(value.trim())
        {
            if path == "N/A" || path.is_empty() {
                continue;
            }
            let mut at = note.parent().unwrap_or(note).to_owned();
            for component in Path::new(&path).components() {
                match component {
                    Component::Normal(name) => at.push(name),
                    Component::CurDir => {}
                    Component::ParentDir if at.pop() => {}
                    _ => return false,
                }
            }
            return super::same_path(&at.to_string_lossy(), &book.to_string_lossy());
        }
    }
    true
}

// A pre-vault profile may already bind a book to a differently named note.
// Match both endpoints to this scan, never open arbitrary profile paths.
fn inherit_pairs(files: &BTreeSet<PathBuf>, desk: &mut DeskData) {
    let key = |p: &Path| {
        let path = crate::win_path::display_path(p);
        if cfg!(windows) {
            path.to_lowercase()
        } else {
            path
        }
    };
    DATA.with_borrow(|profile| {
        if profile.desk.papers.is_empty() {
            return;
        }
        let members: BTreeMap<_, _> = files.iter().map(|p| (key(p), p.as_path())).collect();
        for (book, legacy) in &profile.desk.papers {
            if let Some(&source) = members.get(&key(Path::new(book)))
                && !crate::markdown::supported(source)
                && let Some(note) = legacy.note.as_deref()
                && let Some(&local) = members.get(&key(note))
                && crate::markdown::supported(local)
            {
                let mut paper = legacy.clone();
                paper.note = Some(local.to_owned());
                desk.papers
                    .insert(source.to_string_lossy().into_owned(), paper);
            }
        }
    });
}

fn scan(root: &Path, desk: &mut DeskData, first: bool) -> Result<String, String> {
    let (files, complete) = collect(root);
    if first {
        inherit_pairs(&files, desk);
    }
    let mut notes = BTreeMap::new();
    let mut books = BTreeMap::<_, usize>::new();
    for file in &files {
        let stem = file.with_extension("");
        if crate::markdown::supported(file) {
            // If both .md and .markdown exist, don't guess which is the article note.
            notes
                .entry(stem)
                .and_modify(|p| *p = None)
                .or_insert(Some(file));
        } else {
            *books.entry(stem).or_default() += 1;
        }
    }
    let mut broken = BTreeSet::new();
    let mut claimed = BTreeSet::new();
    for (name, paper) in &desk.papers {
        let path = Path::new(name);
        if !files.contains(path) {
            broken.insert(path.to_owned());
        }
        if let Some(note) = &paper.note
            && (!claimed.insert(note.clone()) || !files.contains(note) || !agrees(note, path))
        {
            broken.insert(note.clone());
        }
    }
    for file in files.iter().filter(|p| !crate::markdown::supported(p)) {
        let key = file.to_str().ok_or(OUTSIDE)?;
        if desk.papers.contains_key(key) {
            // Preserve explicit links and explicit unlinking across restarts.
            continue;
        }
        let stem = file.with_extension("");
        let mut paper = Paper {
            title: file
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            ..Default::default()
        };
        if complete
            && books[&stem] == 1
            && let Some(Some(note)) = notes.get(&stem)
            && !claimed.contains(*note)
        {
            if agrees(note, file) {
                paper.note = Some((*note).clone());
                claimed.insert((*note).clone());
            } else {
                broken.insert((*note).clone());
            }
        }
        desk.papers.insert(key.to_owned(), paper);
    }
    let mut messages = Vec::new();
    if let Some(first) = broken.first() {
        messages.push(format!(
            "Проверьте связи библиотеки ({}). Не найден или не совпадает файл «{}».",
            broken.len(),
            first.strip_prefix(root).unwrap_or(first).display()
        ));
    }
    if !complete {
        messages.push("Сканирование неполное. Проверьте доступ и лимит 50 000 элементов.".into());
    }
    Ok(messages.join(" "))
}
