//! Owned document inspection state. Each worker request is one bounded chunk;
//! the UI schedules another only while the corresponding panel is visible.
use crate::document_reader::{AnnotationRecord, DocumentMetadata, DocumentReader};
use std::{
    collections::HashMap,
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

pub const MAX_RECORDS: usize = 2000;
pub const MAX_TEXT_BYTES: usize = 2 * 1024 * 1024;
pub const ROW_HEIGHT: f32 = 116.0;
pub const MAX_ROWS: usize = 64;

#[derive(Default)]
pub struct Properties {
    pub value: Option<DocumentMetadata>,
    pub failed: bool,
    revision: u64,
    pending: Option<Arc<AtomicBool>>,
}
impl Properties {
    pub fn request(&mut self) -> Option<(u64, Arc<AtomicBool>)> {
        if self.value.is_some() || self.failed || self.pending.is_some() {
            return None;
        }
        self.revision = self.revision.wrapping_add(1);
        let token = Arc::new(AtomicBool::new(false));
        self.pending = Some(Arc::clone(&token));
        Some((self.revision, token))
    }
    pub fn accept(&mut self, revision: u64, result: Result<DocumentMetadata, String>) -> bool {
        if revision != self.revision
            || self
                .pending
                .as_ref()
                .is_none_or(|t| t.load(Ordering::Acquire))
        {
            return false;
        }
        self.pending = None;
        match result {
            Ok(value) => self.value = Some(value),
            Err(_) => self.failed = true,
        }
        true
    }
    fn suspend(&mut self) {
        if let Some(token) = self.pending.take() {
            token.store(true, Ordering::Release);
        }
        self.failed = false;
    }
}

pub struct ReadRequest {
    pub revision: u64,
    pub first: usize,
    pub total: usize,
    pub max_records: usize,
    pub text_budget: usize,
    pub cancelled: Arc<AtomicBool>,
}
pub struct Chunk {
    pub first: usize,
    pub next: usize,
    pub records: Vec<AnnotationRecord>,
    pub errors: usize,
    pub limited: bool,
}

pub fn read_chunk(reader: &dyn DocumentReader, request: &ReadRequest) -> Result<Chunk, String> {
    let mut chunk = Chunk {
        first: request.first,
        next: request.first,
        records: Vec::new(),
        errors: 0,
        limited: false,
    };
    let started = Instant::now();
    let mut bytes = 0;
    while chunk.next < request.total && chunk.next - chunk.first < 8 {
        if request.cancelled.load(Ordering::Acquire) {
            return Err("Чтение комментариев отменено".into());
        }
        if chunk.records.len() >= request.max_records || bytes >= request.text_budget {
            chunk.limited = true;
            break;
        }
        match reader.annotations_page(
            chunk.next,
            request.max_records - chunk.records.len(),
            request.text_budget - bytes,
            &request.cancelled,
        ) {
            Ok(page) => {
                chunk.limited |= page.limited;
                chunk.errors += usize::from(page.had_errors);
                for record in page.records {
                    if record.page != chunk.next
                        || chunk.records.len() >= request.max_records
                        || bytes + record.text_bytes() > request.text_budget
                    {
                        chunk.limited = true;
                        break;
                    }
                    bytes += record.text_bytes();
                    chunk.records.push(record);
                }
            }
            Err(_) if request.cancelled.load(Ordering::Acquire) => {
                return Err("Чтение комментариев отменено".into());
            }
            Err(error) => {
                eprintln!("PDF comments page {}: {error}", chunk.next + 1);
                chunk.errors += 1;
            }
        }
        chunk.next += 1;
        if started.elapsed() >= Duration::from_millis(6) {
            break;
        }
    }
    if request.cancelled.load(Ordering::Acquire) {
        return Err("Чтение комментариев отменено".into());
    }
    Ok(chunk)
}

// A scan chunk contains whole pages, including pages truncated by a limit.
// Index only accepted rows, after both earlier and later parents are present.
#[derive(Default)]
pub struct Replies(HashMap<usize, Vec<usize>>);
impl Replies {
    pub fn append(&mut self, records: &[AnnotationRecord], first: usize) {
        for id in first..records.len() {
            if let Some(parent) = parent_id(records, id) {
                self.0.entry(parent).or_default().push(id);
            }
        }
    }

    pub fn children(&self, parent: usize) -> &[usize] {
        self.0.get(&parent).map_or(&[], Vec::as_slice)
    }
}

fn parent_id(records: &[AnnotationRecord], id: usize) -> Option<usize> {
    let row = records.get(id)?;
    let paperflow_edit::replies::Relation::Reply(slot) = row.relation else {
        return None;
    };
    records
        .binary_search_by_key(&(row.page, slot), |r| (r.page, r.source_index))
        .ok()
        .filter(|&p| p != id)
}

#[derive(Default)]
pub struct Scan {
    pub records: Vec<AnnotationRecord>,
    pub replies: Replies,
    pub bytes: usize,
    pub scanned: usize,
    pub errors: usize,
    pub limited: bool,
    pub done: bool,
    pub failed: bool,
    revision: u64,
    pending: Option<Arc<AtomicBool>>,
}
impl Scan {
    pub fn request(&mut self, total: usize) -> Option<ReadRequest> {
        if self.done || self.failed || self.pending.is_some() {
            return None;
        }
        if self.scanned >= total {
            self.done = true;
            return None;
        }
        if self.records.len() >= MAX_RECORDS || self.bytes >= MAX_TEXT_BYTES {
            self.limited = true;
            self.done = true;
            return None;
        }
        self.revision = self.revision.wrapping_add(1);
        let cancelled = Arc::new(AtomicBool::new(false));
        self.pending = Some(Arc::clone(&cancelled));
        Some(ReadRequest {
            revision: self.revision,
            first: self.scanned,
            total,
            max_records: MAX_RECORDS - self.records.len(),
            text_budget: MAX_TEXT_BYTES - self.bytes,
            cancelled,
        })
    }
    pub fn accept(&mut self, revision: u64, total: usize, result: Result<Chunk, String>) -> bool {
        if revision != self.revision
            || self
                .pending
                .as_ref()
                .is_none_or(|t| t.load(Ordering::Acquire))
        {
            return false;
        }
        self.pending = None;
        let Ok(chunk) = result else {
            self.failed = true;
            return true;
        };
        if chunk.first != self.scanned
            || chunk.next < chunk.first
            || chunk.next > total
            || (chunk.next == chunk.first && !chunk.limited)
        {
            self.failed = true;
            return true;
        }
        self.scanned = chunk.next;
        self.errors += chunk.errors;
        self.limited |= chunk.limited;
        let first = self.records.len();
        for record in chunk.records {
            if record.page < chunk.first
                || record.page >= chunk.next
                || self.records.len() >= MAX_RECORDS
                || self.bytes + record.text_bytes() > MAX_TEXT_BYTES
            {
                self.limited = true;
                self.done = true;
                break;
            }
            self.bytes += record.text_bytes();
            self.records.push(record);
        }
        self.replies.append(&self.records, first);
        self.done |= self.scanned == total
            || self.records.len() == MAX_RECORDS
            || self.bytes == MAX_TEXT_BYTES
            || chunk.next == chunk.first;
        self.limited |= self.scanned < total && self.done;
        true
    }
    fn suspend(&mut self) {
        if let Some(token) = self.pending.take() {
            token.store(true, Ordering::Release);
        }
        self.failed = false;
    }
    pub fn status(&self, total: usize) -> String {
        if self.failed {
            return "Не удалось прочитать комментарии".into();
        }
        if !self.done {
            return format!(
                "Найдено: {} · проверено страниц: {}/{total}",
                self.records.len(),
                self.scanned
            );
        }
        if self.errors > 0 {
            return format!(
                "Найдено: {} · ошибок страниц: {}",
                self.records.len(),
                self.errors
            );
        }
        if self.limited {
            return format!("Показана часть комментариев: {}", self.records.len());
        }
        if self.records.is_empty() {
            "В PDF нет поддерживаемых комментариев".into()
        } else {
            format!("Комментариев: {}", self.records.len())
        }
    }
}

pub struct State {
    pub open: bool,
    pub comments: bool,
    pub properties: Properties,
    pub scan: Scan,
    pub review: crate::review_authors::View,
    pub property_scroll: f32,
    pub comment_scroll: f32,
    pub detail_scroll: f32,
    pub shell_scroll: f32,
    pub selected: Option<usize>,
    pub reply_list: Option<usize>,
    refresh_target: Option<(usize, usize)>,
    pub reveal_selected: bool,
    pub notice: Option<String>,
    pub restore: bool,
    pub dirty: bool,
    pub displayed: Range<usize>,
    pub displayed_page: usize,
}
impl Default for State {
    fn default() -> Self {
        Self {
            open: false,
            comments: false,
            properties: Properties::default(),
            scan: Scan::default(),
            review: crate::review_authors::View::default(),
            property_scroll: 0.0,
            comment_scroll: 0.0,
            detail_scroll: 0.0,
            shell_scroll: 0.0,
            selected: None,
            reply_list: None,
            refresh_target: None,
            reveal_selected: false,
            notice: None,
            restore: true,
            dirty: true,
            displayed: 0..0,
            displayed_page: 0,
        }
    }
}
impl State {
    pub fn suspend(&mut self) {
        self.properties.suspend();
        self.scan.suspend();
        self.restore = true;
        self.dirty = true;
    }
    pub fn refresh(&mut self) {
        self.suspend();
        self.shell_scroll = 0.0;
        self.notice = None;
        if self.comments {
            if let Some(row) = self.selected.and_then(|id| self.scan.records.get(id)) {
                self.refresh_target = Some((row.page, row.source_index));
            }
            // Never reuse a pending request's serial after a manual refresh.
            self.scan = Scan {
                revision: self.scan.revision,
                ..Scan::default()
            };
            self.review.reset();
            self.selected = None;
            self.reply_list = None;
            self.reveal_selected = false;
            self.comment_scroll = 0.0;
            self.detail_scroll = 0.0;
        } else {
            self.properties = Properties::default();
        }
    }
    pub fn range(&self, top: f32, height: f32) -> Range<usize> {
        let count = self.review.visible.len();
        if count == 0 || !top.is_finite() || !height.is_finite() || height <= 0.0 {
            return 0..0;
        }
        let first = ((top.max(0.0) / ROW_HEIGHT).floor() as usize).min(count - 1);
        let start = first.saturating_sub(1);
        let end = (((top.max(0.0) + height) / ROW_HEIGHT).ceil() as usize)
            .saturating_add(1)
            .min(count)
            .min(start + MAX_ROWS);
        start..end.max(first + 1)
    }
    pub fn visible_selection(&self) -> Option<usize> {
        self.selected
            .filter(|id| self.review.includes(&self.scan.records, *id))
    }
    pub fn editable_selection(&self) -> Option<usize> {
        self.visible_selection().filter(|&id| {
            self.scan.records[id].relation == paperflow_edit::replies::Relation::Plain
        })
    }
    pub fn reply_parent(&self, id: usize) -> Option<usize> {
        parent_id(&self.scan.records, id)
    }
    pub fn restore_selection(&mut self) {
        let Some(target) = self.refresh_target else {
            return;
        };
        if self.scan.scanned <= target.0 && !self.scan.done && !self.scan.failed {
            return;
        }
        self.refresh_target = None;
        if let Ok(id) = self
            .scan
            .records
            .binary_search_by_key(&target, |r| (r.page, r.source_index))
        {
            self.selected = Some(id);
            self.reveal_selected = self.visible_selection().is_some();
            self.dirty = true;
        }
    }
    pub fn select_on_read(&mut self, page: usize, slot: usize) {
        self.refresh_target = Some((page, slot));
    }
    pub fn select(&mut self, id: usize) {
        self.refresh_target = None;
        self.reply_list = None;
        self.selected = Some(id);
        self.reveal_selected = true;
        self.detail_scroll = 0.0;
        self.dirty = true;
        self.notice = None;
    }
    pub fn show_replies(&mut self, open: bool) {
        self.reply_list = self
            .visible_selection()
            .filter(|&id| open && !self.scan.replies.children(id).is_empty());
        self.dirty = true;
    }
    pub fn follow_child(&mut self, child: usize) -> Option<usize> {
        let parent = self.visible_selection()?;
        if self.reply_list != Some(parent) || self.reply_parent(child) != Some(parent) {
            return None;
        }
        self.reveal_author(child);
        Some(child)
    }
    pub fn follow_reply(&mut self) -> Option<usize> {
        let parent = self.reply_parent(self.visible_selection()?)?;
        self.reveal_author(parent);
        Some(parent)
    }
    fn reveal_author(&mut self, id: usize) {
        if !self.review.includes(&self.scan.records, id) {
            self.choose_author(0);
        }
    }
    pub fn choose_author(&mut self, index: usize) -> bool {
        if !self.review.choose(index, &self.scan.records) {
            return false;
        }
        self.reply_list = None;
        self.comment_scroll = 0.0;
        self.shell_scroll = 0.0;
        self.restore = true;
        self.dirty = true;
        self.notice = None;
        self.reveal_selected = self.visible_selection().is_some();
        true
    }
    pub fn comments_status(&self, total: usize) -> String {
        let status = self.scan.status(total);
        if !self.review.is_filtered() {
            return status;
        }
        if self.review.visible.is_empty() {
            if self.scan.done && self.scan.errors == 0 && !self.scan.failed && !self.scan.limited {
                "У этого автора нет комментариев".into()
            } else {
                format!("У автора пока нет загруженных записей · {status}")
            }
        } else {
            format!(
                "Показано {} из {} · {status}",
                self.review.visible.len(),
                self.scan.records.len()
            )
        }
    }
}
impl Drop for State {
    fn drop(&mut self) {
        self.suspend();
    }
}

/// Opening the detail area reduces the list height. Keep the newly clicked
/// card visible once, without following it during later independent scrolling.
pub fn list_top(top: f32, height: f32, count: usize, reveal: Option<usize>) -> f32 {
    if !top.is_finite() || !height.is_finite() || height <= 0.0 {
        return 0.0;
    }
    let max = (count as f32 * ROW_HEIGHT - height).max(0.0);
    let mut top = top.clamp(0.0, max);
    if let Some(id) = reveal.filter(|id| *id < count) {
        let start = id as f32 * ROW_HEIGHT;
        top = if height >= ROW_HEIGHT {
            top.clamp((start + ROW_HEIGHT - height).max(0.0), start)
        } else {
            start
        };
    }
    top.min(max)
}

pub fn file_size(bytes: Option<u64>) -> String {
    match bytes {
        None => "Недоступен".into(),
        Some(bytes) if bytes < 1024 => format!("{bytes} байт"),
        Some(bytes) if bytes < 1024 * 1024 => {
            format!("{:.1} КиБ ({bytes} байт)", bytes as f64 / 1024.0)
        }
        Some(bytes) => format!("{:.2} МиБ ({bytes} байт)", bytes as f64 / (1024.0 * 1024.0)),
    }
}

pub use crate::win_path::display_path;

/// Show complete PDF dates without changing their stored time zone. Partial
/// or malformed values remain literal instead of guessing a date/time.
pub fn pdf_date(value: &str) -> String {
    if value.is_empty() {
        return "Не указано".into();
    }
    let Some(raw) = value.strip_prefix("D:") else {
        return value.into();
    };
    if raw.len() < 14 || !raw.as_bytes()[..14].iter().all(u8::is_ascii_digit) {
        return value.into();
    }
    let number = |range: Range<usize>| raw[range].parse::<u32>().unwrap_or(0);
    let (year, month, day, hour, minute, second) = (
        number(0..4),
        number(4..6),
        number(6..8),
        number(8..10),
        number(10..12),
        number(12..14),
    );
    let days = match month {
        4 | 6 | 9 | 11 => 30,
        2 if year.is_multiple_of(400) || (year.is_multiple_of(4) && !year.is_multiple_of(100)) => {
            29
        }
        2 => 28,
        _ => 31,
    };
    if year == 0
        || !(1..=12).contains(&month)
        || day == 0
        || day > days
        || hour > 23
        || minute > 59
        || second > 59
    {
        return value.into();
    }
    let suffix = &raw[14..];
    let zone = if suffix.is_empty() {
        String::new()
    } else if suffix == "Z" {
        " UTC".into()
    } else if suffix.len() == 7
        && matches!(suffix.as_bytes()[0], b'+' | b'-')
        && suffix.as_bytes()[3] == b'\''
        && suffix.as_bytes()[6] == b'\''
        && suffix.as_bytes()[1..3]
            .iter()
            .chain(&suffix.as_bytes()[4..6])
            .all(u8::is_ascii_digit)
        && suffix[1..3].parse::<u32>().unwrap_or(99) <= 23
        && suffix[4..6].parse::<u32>().unwrap_or(99) <= 59
    {
        format!(" UTC{}{}:{}", &suffix[..1], &suffix[1..3], &suffix[4..6])
    } else {
        return value.into();
    };
    format!("{day:02}.{month:02}.{year:04} {hour:02}:{minute:02}:{second:02}{zone}")
}
