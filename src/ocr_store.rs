//! Persistent OCR sidecars. Recognized pages survive tab close and app restart.
//! Files live in the Digamma profile next to DjVu notes, keyed by path, size
//! and modification time of the source document, so a changed book gets a new
//! sidecar and the original file is never touched.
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

/// Profile location: <profile>/ocr-cache-v1/<sha256(path:len:mtime)>.json
fn location(path: &Path) -> Result<PathBuf, &'static str> {
    let stat = fs::metadata(path).map_err(|_| "Не удалось проверить файл документа.")?;
    let key = format!("{:?}:{}:{:?}", path, stat.len(), stat.modified().ok());
    Ok(crate::settings::Store::system()
        .map_err(|_| "Нет доступа к профилю.")?
        .directory
        .join("ocr-cache-v1")
        .join(format!(
            "{}.json",
            paperflow_edit::hex(&paperflow_edit::digest(key.as_bytes()))
        )))
}

fn read(path: &Path) -> Result<Vec<u8>, &'static str> {
    let mut bytes = Vec::new();
    match File::open(path) {
        Ok(f) => {
            f.take(LIMIT + 1)
                .read_to_end(&mut bytes)
                .map_err(|_| "Ошибка чтения сохранённого текста.")?;
        }
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err("Нет доступа к сохранённому тексту."),
    }
    if bytes.len() as u64 > LIMIT {
        return Err("Сохранённый текст превышает 32 МиБ.");
    }
    Ok(bytes)
}

pub struct Stored {
    pub layouts: crate::document_reader::OcrPages,
    pub pages: Vec<usize>,
}

/// Return layouts and page indices. A missing file yields an empty result.
pub fn load(doc: &Path) -> Result<Stored, &'static str> {
    let path = location(doc)?;
    let bytes = read(&path)?;
    if bytes.is_empty() {
        return Ok(Stored {
            layouts: BTreeMap::new(),
            pages: Vec::new(),
        });
    }
    let sidecar: Sidecar =
        serde_json::from_slice(&bytes).map_err(|_| "Сохранённый текст повреждён.")?;
    if !sidecar.valid() {
        return Err("Сохранённый текст создан другой версией или повреждён.");
    }
    let pages = sidecar.page_indices().collect();
    let layouts = sidecar.to_layouts().ok_or("Сохранённый текст повреждён.")?;
    Ok(Stored { layouts, pages })
}

// Cover the entire read-modify-write cycle, including local OCR removal.
fn update(doc: &Path, change: impl FnOnce(&mut Sidecar)) -> Result<(), &'static str> {
    let path = location(doc)?;
    let dir = path.parent().ok_or("Нет папки профиля.")?;
    fs::create_dir_all(dir).map_err(|_| "Не удалось создать папку профиля.")?;
    let lock = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.with_extension("lock"))
        .map_err(|_| "Не удалось открыть файл блокировки.")?;
    lock.try_lock().map_err(|_| "Текст уже сохраняется.")?;
    let bytes = read(&path)?;
    let mut sidecar = if bytes.is_empty() {
        Sidecar::new("ru")
    } else {
        serde_json::from_slice(&bytes).map_err(|_| "Сохранённый текст повреждён.")?
    };
    if !sidecar.valid() {
        return Err("Повреждён кэш распознавания.");
    }
    change(&mut sidecar);
    if sidecar.pages.is_empty() {
        return match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            Err(_) => Err("Не удалось удалить распознавание из профиля."),
        };
    }
    if !sidecar.valid() {
        return Err("Некорректные данные распознавания.");
    }
    let data = serde_json::to_vec(&sidecar).map_err(|_| "Ошибка кодирования текста.")?;
    if data.len() as u64 > LIMIT {
        return Err("Сохранённый текст превышает 32 МиБ.");
    }
    let mut file = tempfile::NamedTempFile::new_in(dir).map_err(|_| "Нет места в профиле.")?;
    file.write_all(&data)
        .and_then(|_| file.as_file().sync_all())
        .map_err(|_| "Не удалось записать текст.")?;
    file.persist(&path)
        .map_err(|_| "Не удалось сохранить текст. Проверьте доступ к папке.")?;
    Ok(())
}

pub fn remove(doc: &Path, page: Option<usize>) -> Result<(), &'static str> {
    update(doc, |cache| {
        cache
            .pages
            .retain(|p| page.is_some_and(|i| i != p.page as usize))
    })
}

pub fn store_page(
    doc: &Path,
    language: &str,
    page: usize,
    layout: &PageTextLayout,
) -> Result<(), &'static str> {
    update(doc, |cache| {
        cache.language = language.to_owned();
        let data = pack(page, layout);
        match cache.pages.binary_search_by_key(&data.page, |p| p.page) {
            Ok(i) => cache.pages[i] = data,
            Err(i) => cache.pages.insert(i, data),
        }
    })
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
