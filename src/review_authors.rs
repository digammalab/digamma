//! Presentation-only author identity, stable colors and source-record indices.
//! Keys are exact decoded author strings; palette collisions never merge names.
use crate::document_reader::AnnotationRecord;
use std::{collections::HashMap, sync::Arc};
use unicode_segmentation::UnicodeSegmentation;

pub const NO_AUTHOR: &str = "Автор не указан";
const NEUTRAL: u32 = 0x677381;
const PALETTE: [u32; 12] = [
    0x1d6e87, 0x7b4ab3, 0xb46424, 0x2d7b57, 0x9b436c, 0x4c62b5, 0x96720d, 0x9a493e, 0x6a6b75,
    0x386f9c, 0x704e82, 0x2d786c,
];

pub fn display_name(name: &str) -> &str {
    if name.is_empty() { NO_AUTHOR } else { name }
}
pub fn color(name: &str) -> u32 {
    if name.is_empty() {
        return NEUTRAL;
    }
    let mut hash = 0x811c9dc5_u32;
    for byte in name.bytes() {
        hash = (hash ^ u32::from(byte)).wrapping_mul(0x01000193);
    }
    // Mix high bits into low bits before indexing a small fixed palette.
    hash ^= hash >> 16;
    hash = hash.wrapping_mul(0x85ebca6b);
    hash ^= hash >> 13;
    hash = hash.wrapping_mul(0xc2b2ae35);
    hash ^= hash >> 16;
    PALETTE[hash as usize % PALETTE.len()]
}
pub fn initials(name: &str) -> String {
    let mut result = String::new();
    for word in name.split_whitespace() {
        let Some(grapheme) = word
            .graphemes(true)
            .find(|g| g.chars().any(char::is_alphanumeric))
        else {
            continue;
        };
        let uppercase = grapheme.to_uppercase();
        let first = uppercase.graphemes(true).next().unwrap_or("?");
        result.push_str(if first.len() <= 16 { first } else { "?" });
        if result.graphemes(true).count() == 2 {
            break;
        }
    }
    if result.is_empty() {
        result.push('?');
    }
    result
}

fn luminance(rgb: u32) -> f64 {
    let channel = |shift| {
        let value = f64::from((rgb >> shift) & 255_u32) / 255.0;
        if value <= 0.04045 {
            value / 12.92
        } else {
            ((value + 0.055) / 1.055).powf(2.4)
        }
    };
    0.2126 * channel(16) + 0.7152 * channel(8) + 0.0722 * channel(0)
}
pub fn ink_for_color(rgb: u32) -> u32 {
    // Keep the twelve author colors unchanged. Dark ink improves readability
    // on the lighter colors that cannot support 4.5:1 white lettering.
    if 1.05 / (luminance(rgb) + 0.05) >= 4.5 {
        0xffffff
    } else {
        0x000000
    }
}

pub struct Author {
    // The map and ordered list share one name allocation.
    pub key: Arc<str>,
    pub count: usize,
}
#[derive(Default)]
pub struct View {
    authors: Vec<Author>,
    by_name: HashMap<Arc<str>, usize>,
    pub visible: Vec<usize>,
    filter: Option<Arc<str>>,
    indexed: usize,
}
impl View {
    fn author(&mut self, name: &str) -> usize {
        if let Some(&id) = self.by_name.get(name) {
            return id;
        }
        let id = self.authors.len();
        let key: Arc<str> = name.into();
        self.by_name.insert(Arc::clone(&key), id);
        self.authors.push(Author { key, count: 0 });
        id
    }
    pub fn sync(&mut self, records: &[AnnotationRecord]) -> bool {
        let reset = records.len() < self.indexed;
        if reset {
            self.reset();
        }
        let changed = reset || self.indexed != records.len();
        for (id, record) in records.iter().enumerate().skip(self.indexed) {
            let author = self.author(&record.author);
            self.authors[author].count += 1;
            if self.matches(&record.author) {
                self.visible.push(id);
            }
        }
        self.indexed = records.len();
        changed
    }
    pub fn is_filtered(&self) -> bool {
        self.filter.is_some()
    }
    fn matches(&self, name: &str) -> bool {
        self.filter.as_deref().is_none_or(|key| key == name)
    }
    pub fn includes(&self, records: &[AnnotationRecord], id: usize) -> bool {
        records
            .get(id)
            .is_some_and(|record| self.matches(&record.author))
    }
    pub fn choose(&mut self, index: usize, records: &[AnnotationRecord]) -> bool {
        // A worker response may have appended records since the last UI paint.
        // Index them before rebuilding so the next sync cannot duplicate rows.
        self.sync(records);
        let next = if index == 0 {
            None
        } else if let Some(author) = self.authors.get(index - 1) {
            Some(Arc::clone(&author.key))
        } else {
            return false;
        };
        if next == self.filter {
            return false;
        }
        self.filter = next;
        self.visible = records
            .iter()
            .enumerate()
            .filter_map(|(id, record)| self.matches(&record.author).then_some(id))
            .collect();
        true
    }
    pub fn choice_index(&self) -> usize {
        self.filter
            .as_deref()
            .and_then(|key| self.by_name.get(key))
            .map_or(0, |id| id + 1)
    }
    pub fn labels(&self) -> Vec<String> {
        std::iter::once(format!("Все авторы · {}", self.indexed))
            .chain(self.authors.iter().map(|author| {
                if author.key.is_empty() {
                    format!("{NO_AUTHOR} · {}", author.count)
                } else {
                    format!("«{}» · {}", author.key, author.count)
                }
            }))
            .collect()
    }
    #[allow(dead_code, reason = "Used by optional GUI diagnostics")]
    pub fn key_bytes(&self) -> usize {
        self.authors.iter().map(|author| author.key.len()).sum()
    }
    pub fn reset(&mut self) {
        self.authors.clear();
        self.by_name.clear();
        self.visible.clear();
        self.indexed = 0;
        // Keep a zero-count choice until this author is found again. The filter
        // never silently changes to another author during a refresh.
        if let Some(key) = self.filter.clone() {
            self.author(&key);
        }
    }
}
