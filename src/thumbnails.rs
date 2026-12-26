//! Bounded thumbnail state and a coalescing, low-priority worker mailbox.
use crate::document_reader::RenderSize;
use crate::document_version::Key;
use std::{
    collections::{HashMap, VecDeque},
    ops::Range,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

pub const ROW_HEIGHT: f32 = 220.0;
pub const CACHE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_VISIBLE: usize = 32;
const MAX_ENTRIES: usize = 128;
const MAX_WIDTH: u32 = 192;
const MAX_HEIGHT: u32 = 240;

pub fn visible_range(top: f32, height: f32, count: usize) -> Range<usize> {
    if count == 0 || !top.is_finite() || !height.is_finite() || height <= 0.0 {
        return 0..0;
    }
    let first = ((top.max(0.0) / ROW_HEIGHT).floor() as usize).min(count - 1);
    let start = first.saturating_sub(1);
    let end = (((top.max(0.0) + height) / ROW_HEIGHT).ceil() as usize)
        .saturating_add(1)
        .min(count)
        .min(start.saturating_add(MAX_VISIBLE));
    start..end.max(first + 1)
}

pub fn reveal_top(index: usize, top: f32, height: f32, count: usize) -> f32 {
    let limit = (count as f32 * ROW_HEIGHT - height).max(0.0);
    let top = top.clamp(0.0, limit);
    let y = index.min(count.saturating_sub(1)) as f32 * ROW_HEIGHT;
    if y >= top && y + ROW_HEIGHT <= top + height {
        top
    } else {
        (y + ROW_HEIGHT / 2.0 - height / 2.0).clamp(0.0, limit)
    }
}

pub fn target_size(width: f32, height: f32, dpi: f32) -> Option<RenderSize> {
    if ![width, height, dpi]
        .into_iter()
        .all(|n| n.is_finite() && n > 0.0)
    {
        return None;
    }
    let max_width = (128.0 * dpi).min(MAX_WIDTH as f32);
    let max_height = (164.0 * dpi).min(MAX_HEIGHT as f32);
    let scale = (max_width / width).min(max_height / height);
    Some(RenderSize {
        width: ((width * scale).floor().max(1.0) as u32).min(MAX_WIDTH),
        height: ((height * scale).floor().max(1.0) as u32).min(MAX_HEIGHT),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Ticket {
    pub page: usize,
    pub serial: u64,
    pub size: RenderSize,
}

pub struct Work {
    pub key: Key,
    pub ticket: Ticket,
    pub cancelled: Arc<AtomicBool>,
}
impl Work {
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

#[derive(Default)]
pub struct Mailbox {
    pending: Mutex<Option<Work>>,
    wake_pending: AtomicBool,
}
impl Mailbox {
    /// Return true only when a channel wake-up is needed. Cancelling/replacing
    /// pending work never resets that flag, so input bursts cannot queue wakes.
    pub fn submit(&self, work: Work) -> bool {
        if let Some(old) = self.pending.lock().unwrap().replace(work) {
            old.cancelled.store(true, Ordering::Release);
        }
        !self.wake_pending.swap(true, Ordering::AcqRel)
    }
    pub fn wake_received(&self) {
        self.wake_pending.store(false, Ordering::Release);
    }
    pub fn cancel_document(&self, key: Key) {
        let mut pending = self.pending.lock().unwrap();
        if pending.as_ref().is_some_and(|work| work.key == key)
            && let Some(work) = pending.take()
        {
            work.cancelled.store(true, Ordering::Release);
        }
    }
    pub fn has_work(&self) -> bool {
        self.pending.lock().unwrap().is_some()
    }
    pub fn take(&self) -> Option<Work> {
        self.pending
            .lock()
            .unwrap()
            .take()
            .filter(|work| !work.is_cancelled())
    }
}

struct Entry {
    page: usize,
    size: RenderSize,
    bytes: usize,
}

pub struct State {
    pub open: bool,
    pub scroll_top: f32,
    pub restore_scroll: bool,
    pub last_current: usize,
    // Empty means source order. The viewer and rendering cache always use source IDs.
    pub order: Vec<usize>,
    view: Vec<usize>,
    cache: VecDeque<Entry>,
    bytes: usize,
    failed: HashMap<usize, RenderSize>,
    pending: Option<(Ticket, Arc<AtomicBool>)>,
    serial: u64,
}

impl Default for State {
    fn default() -> Self {
        Self {
            open: true,
            scroll_top: 0.0,
            restore_scroll: true,
            last_current: 0,
            view: Vec::new(),
            order: Vec::new(),
            cache: VecDeque::new(),
            bytes: 0,
            failed: HashMap::new(),
            pending: None,
            serial: 0,
        }
    }
}

impl State {
    #[allow(
        dead_code,
        reason = "Read-only accounting for diagnostic GUI builds and tests"
    )]
    pub fn bytes(&self) -> usize {
        self.bytes
    }
    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }
    pub fn source_page(&self, slot: usize) -> usize {
        self.order.get(slot).copied().unwrap_or(slot)
    }
    pub fn slot(&self, page: usize) -> usize {
        self.order.iter().position(|&id| id == page).unwrap_or(page)
    }
    pub fn move_before(&mut self, count: usize, from: usize, gap: usize) {
        if from >= count || gap > count || gap == from || gap == from + 1 {
            return;
        }
        if self.order.is_empty() {
            self.order.extend(0..count);
        }
        let id = self.order.remove(from);
        self.order
            .insert(if gap > from { gap - 1 } else { gap }, id);
        if self.order.iter().copied().eq(0..count) {
            self.order.clear();
        }
    }
    pub fn set_view(&mut self, slots: Range<usize>) -> Vec<usize> {
        if self
            .view
            .iter()
            .copied()
            .eq(slots.clone().take(MAX_VISIBLE).map(|i| self.source_page(i)))
        {
            return Vec::new();
        }
        let view = slots
            .take(MAX_VISIBLE)
            .map(|i| self.source_page(i))
            .collect::<Vec<_>>();
        if self
            .pending
            .as_ref()
            .is_some_and(|(t, _)| !view.contains(&t.page))
        {
            self.cancel();
        }
        let cleared = self
            .failed
            .keys()
            .copied()
            .filter(|page| !view.contains(page))
            .collect();
        self.failed.retain(|page, _| view.contains(page));
        self.view = view;
        cleared
    }
    pub fn cached(&mut self, page: usize, size: RenderSize) -> bool {
        let Some(slot) = self.cache.iter().position(|entry| entry.page == page) else {
            return false;
        };
        let entry = self.cache.remove(slot).unwrap();
        let covers = entry.size.width >= size.width && entry.size.height >= size.height;
        self.cache.push_back(entry);
        covers
    }
    pub fn request(&mut self, page: usize, size: RenderSize) -> Option<(Ticket, Arc<AtomicBool>)> {
        if self.pending.is_some()
            || !self.view.contains(&page)
            || self.failed.get(&page) == Some(&size)
            || size.width == 0
            || size.height == 0
            || size.width > MAX_WIDTH
            || size.height > MAX_HEIGHT
        {
            return None;
        }
        self.serial = self.serial.wrapping_add(1);
        let ticket = Ticket {
            page,
            serial: self.serial,
            size,
        };
        let cancelled = Arc::new(AtomicBool::new(false));
        self.pending = Some((ticket, Arc::clone(&cancelled)));
        Some((ticket, cancelled))
    }
    fn finish(&mut self, ticket: Ticket) -> bool {
        if self
            .pending
            .as_ref()
            .is_none_or(|(pending, _)| *pending != ticket)
        {
            return false;
        }
        let (_, cancelled) = self.pending.take().unwrap();
        !cancelled.load(Ordering::Acquire) && self.view.contains(&ticket.page)
    }
    fn remove(&mut self, page: usize) {
        if let Some(slot) = self.cache.iter().position(|entry| entry.page == page) {
            self.bytes -= self.cache.remove(slot).unwrap().bytes;
        }
    }
    pub fn accept(&mut self, ticket: Ticket) -> Option<Vec<usize>> {
        if !self.finish(ticket) {
            return None;
        }
        self.remove(ticket.page);
        self.failed.remove(&ticket.page);
        let bytes = ticket.size.width as usize * ticket.size.height as usize * 4;
        self.cache.push_back(Entry {
            page: ticket.page,
            size: ticket.size,
            bytes,
        });
        self.bytes += bytes;
        let mut evicted = Vec::new();
        while self.bytes > CACHE_BYTES || self.cache.len() > MAX_ENTRIES {
            // All 32 visible previews together fit below CACHE_BYTES.
            let slot = self
                .cache
                .iter()
                .position(|entry| !self.view.contains(&entry.page))
                .unwrap_or(0);
            let entry = self.cache.remove(slot).unwrap();
            self.bytes -= entry.bytes;
            evicted.push(entry.page);
        }
        Some(evicted)
    }
    pub fn fail(&mut self, ticket: Ticket) -> bool {
        if !self.finish(ticket) {
            return false;
        }
        self.remove(ticket.page);
        self.failed.insert(ticket.page, ticket.size);
        true
    }
    pub fn cancel(&mut self) {
        if let Some((_, token)) = self.pending.take() {
            token.store(true, Ordering::Release);
        }
    }
    pub fn suspend(&mut self) -> Vec<usize> {
        self.cancel();
        self.view.clear();
        self.bytes = 0;
        self.restore_scroll = true;
        self.cache
            .drain(..)
            .map(|entry| entry.page)
            .chain(self.failed.drain().map(|(page, _)| page))
            .collect()
    }
}
impl Drop for State {
    fn drop(&mut self) {
        self.cancel();
    }
}
