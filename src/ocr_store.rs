//! Persistent OCR sidecars. Recognized pages survive tab close and app restart.
//! Files live in the Digamma profile next to DjVu notes, keyed by a fingerprint
//! of the book. Renaming a book leaves the recognized text available.
use crate::document_reader::{MAX_SELECTION_GLYPHS, MAX_SELECTION_TEXT_BYTES, PageTextLayout};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{ErrorKind, Read, Write},
    path::{Path, PathBuf},
};

pub const LIMIT: u64 = 32 * 1024 * 1024;
pub const MAX_PAGES: usize = 4096;

/// One recognized page. Glyphs carry normalized 0..1 rectangles.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Page {
    /// Zero-based page index in the document.
    pub page: u32,
    pub text: String,
    pub glyphs: Vec<Record>,
}

/// One word zone: a UTF-8 range in `text` plus a normalized rectangle.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Record {
    pub start: u32,
    pub end: u32,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// Whole sidecar for one document revision.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Sidecar {
    pub version: u8,
    /// "ru", "en" or "ru+en" — the language mode used for recognition.
    pub language: String,
    /// Recognized pages in document order.
    pub pages: Vec<Page>,
}

impl Sidecar {
    pub fn new(language: &str) -> Self {
        Self {
            version: 1,
            language: language.to_owned(),
            pages: Vec::new(),
        }
    }
    pub fn page_indices(&self) -> impl Iterator<Item = usize> + '_ {
        self.pages.iter().map(|p| p.page as usize)
    }
    fn valid(&self) -> bool {
        self.version == 1
            && !self.language.is_empty()
            && self.language.len() <= 16
            && self.pages.len() <= MAX_PAGES
            && self.pages.iter().all(|p| {
                (p.page as u64) <= (u32::MAX as u64) / 2
                    && p.text.len() <= MAX_SELECTION_TEXT_BYTES
                    && p.glyphs.len() <= MAX_SELECTION_GLYPHS
                    && p.glyphs.iter().enumerate().all(|(i, g)| {
                        let last = i == 0
                            || (p.glyphs[i - 1].end as usize) <= g.start as usize;
                        last
                            && g.start < g.end
                            && p.text.is_char_boundary(g.start as usize)
                            && p.text.is_char_boundary(g.end as usize)
                            && g.x >= 0.0
                            && g.x + g.width <= 1.000001
                            && g.y >= 0.0
                            && g.y + g.height <= 1.000001
                            && g.width > 0.0
                            && g.height > 0.0
                    })
            })
            // The document order must stay sorted for binary search inserts.
            && self
                .pages
                .windows(2)
                .all(|w| w[0].page < w[1].page)
    }
    fn to_layouts(&self) -> Option<crate::document_reader::OcrPages> {
        use crate::document_reader::{TextGlyph, TextRect};
        let mut map = BTreeMap::new();
        for page in &self.pages {
            let mut glyphs = Vec::with_capacity(page.glyphs.len());
            for record in &page.glyphs {
                glyphs.push(TextGlyph {
                    range: record.start as usize..record.end as usize,
                    rect: TextRect {
                        x: record.x,
                        y: record.y,
                        width: record.width,
                        height: record.height,
                        coarse: true,
                    },
                });
            }
            let layout = PageTextLayout::new(page.text.clone(), glyphs).ok()?;
            map.insert(page.page as usize, std::sync::Arc::new(layout));
        }
        Some(map)
    }
}

/// v1 JSON, live page directory and lock share the document revision key.
fn location(path: &Path) -> Result<PathBuf> {
    let root = crate::settings::Store::system()
        .map_err(|_| "Нет доступа к профилю.")?
        .directory
        .join("ocr-cache-v1");
    crate::doc_identity::profile_file(path, &root)
        .map_err(|_| "Не удалось проверить файл документа.")
}

type Result<T> = std::result::Result<T, &'static str>;
const DAMAGED: &str = "Сохранённый текст повреждён.";
const TOO_LARGE: &str = "Сохранённый текст превышает 32 МиБ.";
const TOO_MANY: &str = "В кэше распознавания уже 4096 страниц.";
const IO: &str = "Не удалось прочитать кэш распознавания.";
const WRITE: &str = "Не удалось записать текст. Проверьте место и доступ к папке профиля.";
pub(super) const STALE: &str = "Файл изменился или распознавание остановлено.";

// Old and new clients use the same lock, including the first migration.
// Readers never see a partially installed directory or an in-flight removal.
fn lock(path: &Path) -> Result<File> {
    let dir = path.parent().ok_or("Нет папки профиля.")?;
    fs::create_dir_all(dir).map_err(|_| "Не удалось создать папку профиля.")?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(path.with_extension("lock"))
        .map_err(|_| "Не удалось открыть файл блокировки.")?;
    lock.try_lock().map_err(|_| "Текст уже сохраняется.")?;
    Ok(lock)
}

fn read(path: &Path, remaining: u64) -> Result<Sidecar> {
    let mut bytes = Vec::new();
    File::open(path)
        .map_err(|_| IO)?
        .take(remaining + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| IO)?;
    if bytes.len() as u64 > remaining {
        return Err(TOO_LARGE);
    }
    let data: Sidecar = serde_json::from_slice(&bytes).map_err(|_| DAMAGED)?;
    if !data.valid() {
        return Err(DAMAGED);
    }
    Ok(data)
}

pub struct Stored {
    pub layouts: crate::document_reader::OcrPages,
    pub pages: Vec<usize>,
}

// Directory entries form the index. The size of each complete JSON record
// includes version, language and all separators. Staging files live outside.
#[derive(Default)]
struct Index {
    sizes: BTreeMap<u32, u64>,
    bytes: u64,
}

impl Index {
    fn insert(&mut self, page: u32, bytes: u64) -> Result<()> {
        let old = self.sizes.get(&page);
        if old.is_none() && self.sizes.len() >= MAX_PAGES {
            return Err(TOO_MANY);
        }
        let other = self.bytes - old.copied().unwrap_or(0);
        if bytes > LIMIT - other {
            return Err(TOO_LARGE);
        }
        self.bytes = other + bytes;
        self.sizes.insert(page, bytes);
        Ok(())
    }

    fn scan(dir: &Path) -> Result<Self> {
        let mut index = Self::default();
        for entry in fs::read_dir(dir).map_err(|_| IO)? {
            let entry = entry.map_err(|_| IO)?;
            let name = entry.file_name();
            let page = name
                .to_str()
                .and_then(|n| n.strip_suffix(".json"))
                .and_then(|s| s.parse::<u32>().ok())
                .ok_or(DAMAGED)?;
            let meta = entry.metadata().map_err(|_| IO)?;
            if !meta.is_file() || meta.len() == 0 || name != format!("{page}.json").as_str() {
                return Err(DAMAGED);
            }
            index.insert(page, meta.len())?;
        }
        Ok(index)
    }
}

fn one(dir: &Path, page: u32, bytes: u64) -> Result<Sidecar> {
    let data = read(&dir.join(format!("{page}.json")), bytes)?;
    if !data.page_indices().eq([page as usize]) {
        return Err(DAMAGED);
    }
    Ok(data)
}

pub fn load(doc: &Path) -> Result<Stored> {
    let path = location(doc)?;
    let dir = path.with_extension("pages");
    let mut layouts = BTreeMap::new();
    if !path.try_exists().map_err(|_| IO)? && !dir.try_exists().map_err(|_| IO)? {
        return Ok(Stored {
            layouts,
            pages: Vec::new(),
        });
    }
    let _lock = lock(&path)?;
    if dir.try_exists().map_err(|_| IO)? {
        for (page, bytes) in Index::scan(&dir)?.sizes {
            let record = one(&dir, page, bytes)?;
            layouts.extend(record.to_layouts().ok_or(DAMAGED)?);
        }
    } else if path.try_exists().map_err(|_| IO)? {
        layouts = read(&path, LIMIT)?.to_layouts().ok_or(DAMAGED)?;
    }
    let pages = layouts.keys().copied().collect();
    Ok(Stored { layouts, pages })
}

// One index per writer thread, bounded by MAX_PAGES. The lock file stores
// only an invalidation counter, never authoritative page data. Increment it
// under the OS lock *before* mutation. A failed/interrupted write forces
// other writers to rescan. A fresh process and load() always scan from disk.
thread_local! {
    static LAST_INDEX: std::cell::Cell<Option<(PathBuf,u64,Index)>> = const { std::cell::Cell::new(None) };
}

fn generation(lock: &mut File) -> Result<u64> {
    let mut buffer = [0; 8];
    match lock.metadata().map_err(|_| IO)?.len() {
        0 => (),
        8 => {
            lock.read_exact(&mut buffer).map_err(|_| IO)?;
        }
        _ => return Err(DAMAGED),
    }
    Ok(u64::from_le_bytes(buffer))
}

fn advance(lock: &mut File, expected: Option<u64>) -> Result<(u64, u64)> {
    use std::io::Seek;
    let old = generation(lock)?;
    if expected.is_some_and(|tag| tag != old) {
        return Err(STALE);
    }
    let next = old.checked_add(1).ok_or(DAMAGED)?;
    lock.rewind()
        .and_then(|_| lock.write_all(&next.to_le_bytes()))
        .map_err(|_| WRITE)?;
    Ok((old, next))
}

struct Staged {
    tmp: tempfile::NamedTempFile,
    page: u32,
    bytes: u64,
}

fn write_record(file: &mut impl Write, bytes: &[u8]) -> std::io::Result<()> {
    file.write_all(bytes)
}

fn stage(parent: &Path, language: &str, page: Page) -> Result<Staged> {
    let n = page.page;
    let mut data = Sidecar::new(language);
    data.pages.push(page);
    if !data.valid() {
        return Err("Некорректные данные распознавания.");
    }
    let bytes = serde_json::to_vec(&data).map_err(|_| "Ошибка кодирования текста.")?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(|_| WRITE)?;
    write_record(&mut tmp, &bytes)
        .and_then(|_| tmp.as_file().sync_all())
        .map_err(|_| WRITE)?;
    Ok(Staged {
        tmp,
        page: n,
        bytes: bytes.len() as u64,
    })
}

impl Staged {
    fn publish(self, dir: &Path, index: &mut Index, current: &impl Fn() -> bool) -> Result<()> {
        index.insert(self.page, self.bytes)?;
        if !current() {
            return Err(STALE);
        }
        self.tmp
            .persist(dir.join(format!("{}.json", self.page)))
            .map_err(|_| WRITE)?;
        Ok(())
    }
}

fn discard(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(_) => Err("Не удалось удалить распознавание из профиля."),
    }
}

// Read v1 directly until its first edit. Stage all surviving pages and
// install the directory in one rename. From that moment it wins even after
// a crash before unlinking the legacy JSON. Never fall back on individual
// missing pages. Keep the directory when the last page is removed.
fn update(
    path: PathBuf,
    page: u32,
    replacement: Option<(u64, Staged)>,
    current: impl Fn() -> bool,
) -> Result<()> {
    let dir = path.with_extension("pages");
    let mut lock = lock(&path)?;
    if !current() {
        return Err(STALE);
    }
    let (old, next) = advance(&mut lock, replacement.as_ref().map(|(tag, _)| *tag))?;
    let mut index;
    if dir.try_exists().map_err(|_| IO)? {
        index = match LAST_INDEX.take() {
            Some((key, tag, idx)) if key == dir && tag == old => idx,
            _ => Index::scan(&dir)?,
        };
        if let Some(size) = index.sizes.get(&page) {
            one(&dir, page, *size)?;
        }
        if let Some((_, data)) = replacement {
            data.publish(&dir, &mut index, &current)?;
        } else if let Some(bytes) = index.sizes.remove(&page) {
            if !current() {
                return Err(STALE);
            }
            discard(&dir.join(format!("{page}.json")))?;
            index.bytes -= bytes;
        }
    } else {
        index = Index::default();
        let parent = path.parent().ok_or(WRITE)?;
        let staging = tempfile::tempdir_in(parent).map_err(|_| WRITE)?;
        let legacy = path.try_exists().map_err(|_| IO)?;
        if legacy {
            let base = read(&path, LIMIT)?;
            for data in base.pages {
                if data.page != page {
                    stage(parent, &base.language, data)?.publish(
                        staging.path(),
                        &mut index,
                        &current,
                    )?;
                }
            }
        }
        if let Some((_, data)) = replacement {
            data.publish(staging.path(), &mut index, &current)?;
        }
        if !current() {
            return Err(STALE);
        }
        fs::rename(staging.path(), &dir).map_err(|_| WRITE)?;
        if legacy {
            discard(&path)?;
        }
    }
    LAST_INDEX.set(Some((dir, next, index)));
    Ok(())
}

// A first single-page deletion in a legacy book may stage thousands of
// surviving records. The UI schedules this exceptional path on a worker.
pub(super) fn needs_migration(doc: &Path) -> Result<bool> {
    let path = location(doc)?;
    Ok(path.try_exists().map_err(|_| IO)?
        && !path.with_extension("pages").try_exists().map_err(|_| IO)?)
}

pub(super) fn remove_page_if(doc: &Path, page: usize, current: impl Fn() -> bool) -> Result<()> {
    update(
        location(doc)?,
        u32::try_from(page).map_err(|_| DAMAGED)?,
        None,
        current,
    )
}

pub fn remove(doc: &Path, page: Option<usize>) -> Result<()> {
    if let Some(page) = page {
        return remove_page_if(doc, page, || true);
    }
    let path = location(doc)?;
    let mut lock = lock(&path)?;
    advance(&mut lock, None)?;
    discard(&path)?;
    let dir = path.with_extension("pages");
    if dir.try_exists().map_err(|_| IO)? {
        // Detach the entire cache in one operation; cleanup is confined to
        // this profile's temporary directory.
        let trash = tempfile::tempdir_in(path.parent().ok_or(WRITE)?).map_err(|_| WRITE)?;
        fs::rename(dir, trash.path().join("removed")).map_err(|_| WRITE)?;
        trash.close().map_err(|_| WRITE)?;
    }
    Ok(())
}

// Capture the cache revision before recognition. Never keep a file lock
// during OCR, JSON encoding or sync_all for the pending page.
pub(super) struct Permit {
    path: PathBuf,
    tag: u64,
}

pub(super) fn prepare(doc: &Path) -> Result<Permit> {
    let path = location(doc)?;
    let tag = generation(&mut lock(&path)?)?;
    Ok(Permit { path, tag })
}

impl Permit {
    pub(super) fn store(
        self,
        language: &str,
        page: usize,
        layout: &PageTextLayout,
        current: impl Fn() -> bool,
    ) -> Result<()> {
        let n = u32::try_from(page).map_err(|_| "Неверный номер страницы.")?;
        if !current() {
            return Err(STALE);
        }
        let data = stage(
            self.path.parent().ok_or(WRITE)?,
            language,
            pack(page, layout),
        )?;
        update(self.path, n, Some((self.tag, data)), current)
    }
}

#[allow(dead_code, reason = "Synchronous API for callers without an OCR task")]
pub fn store_page(doc: &Path, language: &str, page: usize, layout: &PageTextLayout) -> Result<()> {
    prepare(doc)?.store(language, page, layout, || true)
}

fn pack(page: usize, layout: &PageTextLayout) -> Page {
    Page {
        page: page as u32,
        text: layout.text.clone(),
        glyphs: layout
            .glyphs
            .iter()
            .map(|g| Record {
                start: g.range.start as u32,
                end: g.range.end as u32,
                x: g.rect.x,
                y: g.rect.y,
                width: g.rect.width,
                height: g.rect.height,
            })
            .collect(),
    }
}
