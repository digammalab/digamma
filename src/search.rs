//! Incremental literal search; native readers never leave their owning worker.
use crate::document_reader::{DocumentReader, TextRect};
use std::{
    collections::{HashMap, VecDeque},
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub const MAX_QUERY_CHARS: usize = 256;
pub const MAX_HITS: usize = 5000;
pub const TEXT_CACHE_BYTES: usize = 8 * 1024 * 1024;
const MAX_PAGE_TEXT_BYTES: usize = 4 * 1024 * 1024;
const MAX_CACHE_ENTRIES: usize = 4096;

#[derive(Clone, Debug, PartialEq)]
pub struct SearchHit {
    pub page: usize,
    /// Byte range in original, unnormalized UTF-8 text, not a PDFium index.
    pub range: Range<usize>,
    pub snippet: String,
    pub rects: Vec<TextRect>,
}

#[derive(Debug)]
pub struct SearchUpdate {
    pub revision: u64,
    pub hits: Vec<SearchHit>,
    pub scanned: usize,
    pub total: usize,
    pub text_pages: usize,
    pub errors: usize,
    pub last_error: Option<String>,
    pub done: bool,
    pub limited: bool,
}

struct CachedText {
    text: Arc<Option<String>>,
    bytes: usize,
}

pub struct TextCache {
    entries: HashMap<(u64, usize), CachedText>,
    order: VecDeque<(u64, usize)>,
    bytes: usize,
    budget: usize,
}

impl TextCache {
    #[allow(
        dead_code,
        reason = "Read-only diagnostics are also used by standalone profiling probes"
    )]
    pub fn bytes(&self) -> usize {
        self.bytes
    }

    #[allow(
        dead_code,
        reason = "Read-only diagnostics are also used by standalone profiling probes"
    )]
    pub fn entries(&self) -> usize {
        self.entries.len()
    }

    pub fn new(budget: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            bytes: 0,
            budget,
        }
    }

    pub fn remove_document(&mut self, generation: u64) {
        self.entries.retain(|&(doc, _), entry| {
            if doc == generation {
                self.bytes -= entry.bytes;
                false
            } else {
                true
            }
        });
        self.order.retain(|&(doc, _)| doc != generation);
    }

    fn read(
        &mut self,
        generation: u64,
        page: usize,
        reader: &dyn DocumentReader,
    ) -> Result<Arc<Option<String>>, String> {
        let key = (generation, page);
        if let Some(entry) = self.entries.get(&key) {
            self.order.retain(|candidate| *candidate != key);
            self.order.push_back(key);
            return Ok(Arc::clone(&entry.text));
        }
        let text = Arc::new(reader.page_text(page)?);
        let cost = 64 + text.as_ref().as_ref().map_or(0, String::capacity);
        if cost <= self.budget
            && text
                .as_ref()
                .as_ref()
                .is_none_or(|text| text.len() <= MAX_PAGE_TEXT_BYTES)
        {
            while self.bytes + cost > self.budget || self.entries.len() >= MAX_CACHE_ENTRIES {
                let Some(old) = self.order.pop_front() else {
                    break;
                };
                if let Some(entry) = self.entries.remove(&old) {
                    self.bytes -= entry.bytes;
                }
            }
            self.bytes += cost;
            self.entries.insert(
                key,
                CachedText {
                    text: Arc::clone(&text),
                    bytes: cost,
                },
            );
            self.order.push_back(key);
        }
        debug_assert!(self.bytes <= self.budget);
        Ok(text)
    }
}

fn fold(text: &str, cancelled: &AtomicBool) -> Option<String> {
    let mut result = String::with_capacity(text.len());
    for (number, ch) in text.chars().enumerate() {
        if number.is_multiple_of(1024) && cancelled.load(Ordering::Relaxed) {
            return None;
        }
        result.extend(ch.to_lowercase());
    }
    Some(result)
}

fn context(text: &str, range: &Range<usize>) -> String {
    let start = text[..range.start]
        .char_indices()
        .rev()
        .nth(40)
        .map_or(0, |(i, _)| i);
    let end = text[range.end..]
        .char_indices()
        .nth(40)
        .map_or(text.len(), |(i, _)| range.end + i);
    format!(
        "{}{}[{}]{}{}",
        if start > 0 { "…" } else { "" },
        &text[start..range.start],
        &text[range.clone()],
        &text[range.end..end],
        if end < text.len() { "…" } else { "" }
    )
    .replace(['\r', '\n', '\t'], " ")
}

pub(crate) fn find_page(
    text: &str,
    needle: &str,
    page: usize,
    remaining: usize,
    cancelled: &AtomicBool,
) -> Option<Vec<SearchHit>> {
    if needle.is_empty() || remaining == 0 {
        return Some(Vec::new());
    }
    let folded = fold(text, cancelled)?;
    let mut hits = Vec::new();
    // Map monotonically increasing matches back to the source in one pass.
    // Keeping just one span avoids an O(character count) offset table.
    let mut source = text.char_indices();
    let mut folded_end = 0;
    let mut span = (0..0, 0..0);
    for (start, matched) in folded.match_indices(needle) {
        if cancelled.load(Ordering::Relaxed) {
            return None;
        }
        let end = start + matched.len();
        while span.0.end <= start {
            let (raw, ch) = source.next()?;
            let width: usize = ch.to_lowercase().map(char::len_utf8).sum();
            span = (folded_end..folded_end + width, raw..raw + ch.len_utf8());
            folded_end += width;
        }
        let raw_start = span.1.start;
        while span.0.end < end {
            let (raw, ch) = source.next()?;
            let width: usize = ch.to_lowercase().map(char::len_utf8).sum();
            span = (folded_end..folded_end + width, raw..raw + ch.len_utf8());
            folded_end += width;
        }
        let range = raw_start..span.1.end;
        if hits
            .last()
            .is_some_and(|hit: &SearchHit| hit.range == range)
        {
            continue;
        }
        let snippet = context(text, &range);
        hits.push(SearchHit {
            page,
            range,
            snippet,
            rects: Vec::new(),
        });
        if hits.len() == remaining {
            break;
        }
    }
    Some(hits)
}

pub struct SearchJob {
    pub ocr: crate::document_reader::OcrPages,
    revision: u64,
    needle: String,
    cancelled: Arc<AtomicBool>,
    total: usize,
    scanned: usize,
    found: usize,
    text_pages: usize,
    errors: usize,
    last_error: Option<String>,
}

impl SearchJob {
    pub fn new(revision: u64, query: &str, total: usize, cancelled: Arc<AtomicBool>) -> Self {
        Self {
            revision,
            ocr: Default::default(),
            needle: query.chars().flat_map(char::to_lowercase).collect(),
            cancelled,
            total,
            scanned: 0,
            found: 0,
            text_pages: 0,
            errors: 0,
            last_error: None,
        }
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    /// At most one native text extraction. Caller drains render/open/close
    /// commands before scheduling the next step. Cancellation discards output.
    pub fn step(
        &mut self,
        generation: u64,
        reader: &dyn DocumentReader,
        cache: &mut TextCache,
    ) -> Option<SearchUpdate> {
        if self.is_cancelled() {
            return None;
        }
        let mut hits = Vec::new();
        if self.scanned < self.total && !self.needle.is_empty() {
            let ocr = self.ocr.get(&self.scanned);
            let page_text = match ocr {
                Some(layout) => Ok(Arc::new(Some(layout.text.clone()))),
                None => cache.read(generation, self.scanned, reader),
            };
            match page_text {
                Ok(text) => {
                    if let Some(text) = text.as_ref() {
                        self.text_pages += 1;
                        if text.len() > MAX_PAGE_TEXT_BYTES {
                            self.errors += 1;
                            self.last_error =
                                Some("Текст страницы превышает ограничение поиска (4 МиБ)".into());
                        } else {
                            hits = find_page(
                                text,
                                &self.needle,
                                self.scanned,
                                MAX_HITS - self.found,
                                &self.cancelled,
                            )?;
                            if !hits.is_empty() && !self.is_cancelled() {
                                let ranges =
                                    hits.iter().map(|hit| hit.range.clone()).collect::<Vec<_>>();
                                let highlights = if let Some(layout) = ocr {
                                    Ok(ranges
                                        .iter()
                                        .map(|range| {
                                            let mut rects = Vec::new();
                                            let first = layout
                                                .glyphs
                                                .partition_point(|g| g.range.end <= range.start);
                                            for word in &layout.glyphs[first..] {
                                                if word.range.start >= range.end {
                                                    break;
                                                }
                                                crate::document_reader::push_text_rect(
                                                    &mut rects, word.rect,
                                                );
                                            }
                                            rects
                                        })
                                        .collect::<Vec<_>>())
                                } else {
                                    reader.page_highlights(
                                        self.scanned,
                                        text,
                                        &ranges,
                                        &self.cancelled,
                                    )
                                };
                                match highlights {
                                    Ok(rects) if rects.len() == hits.len() => {
                                        for (hit, rects) in hits.iter_mut().zip(rects) {
                                            hit.rects = rects;
                                        }
                                    }
                                    Err(error) => eprintln!(
                                        "Highlight geometry unavailable on page {}: {error}",
                                        self.scanned + 1
                                    ),
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                Err(message) => {
                    self.errors += 1;
                    self.last_error = Some(message);
                }
            }
            self.scanned += 1;
            self.found += hits.len();
        }
        if self.is_cancelled() {
            return None;
        }
        let limited = self.found >= MAX_HITS;
        Some(SearchUpdate {
            revision: self.revision,
            hits,
            scanned: self.scanned,
            total: self.total,
            text_pages: self.text_pages,
            errors: self.errors,
            last_error: self.last_error.clone(),
            done: self.scanned == self.total || limited || self.needle.is_empty(),
            limited,
        })
    }
}
