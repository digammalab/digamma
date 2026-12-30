//! UI-owned selection anchors and visible-page maps; cooperative worker copying.
use crate::document_reader::{
    DocumentReader, PageLink, PageTextLayout, TextGlyph, TextRect, push_text_rect_bounded,
};
use crate::search_state::CancelOnDrop;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    ops::Range,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

pub const LAYOUT_CACHE_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_COPY_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Anchor {
    pub page: usize,
    pub range: Range<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub start: Anchor,
    pub end: Anchor,
}

impl Span {
    pub fn between(a: &Anchor, b: &Anchor) -> Self {
        let (start, end) = if (a.page, a.range.start) <= (b.page, b.range.start) {
            (a, b)
        } else {
            (b, a)
        };
        Self {
            start: start.clone(),
            end: end.clone(),
        }
    }

    pub fn range(&self, page: usize, len: usize) -> Option<Range<usize>> {
        if page < self.start.page || page > self.end.page {
            return None;
        }
        Some(
            if page == self.start.page {
                self.start.range.start
            } else {
                0
            }..if page == self.end.page {
                self.end.range.end
            } else {
                len
            },
        )
    }
}

pub struct Drag {
    pub origin: (f32, f32),
    pub pointer: (f32, f32),
    pub anchor: Anchor,
    pub moved: bool,
}

#[derive(Default)]
pub struct SelectionState {
    pub ocr: crate::document_reader::OcrPages,
    /// Link areas of the pages that have a layout answer.
    pub links: BTreeMap<usize, Vec<PageLink>>,
    pub layouts: BTreeMap<usize, Result<Option<PageTextLayout>, String>>,
    pub pending: HashMap<usize, (u64, CancelOnDrop)>,
    pub selected: Option<Span>,
    /// A PDF region can span noncontiguous text. Never copy intervening lines.
    pub cited_area: Option<(usize, TextRect)>,
    pub drag: Option<Drag>,
    pub message: String,
    pub revision: u64,
    pub copying: bool,
    pub copy_cancelled: CancelOnDrop,
    pub painted: HashSet<usize>,
    next_ticket: u64,
}

impl SelectionState {
    pub fn cache_bytes(&self) -> usize {
        self.layouts
            .values()
            .filter_map(|r| r.as_ref().ok()?.as_ref())
            .map(|layout| {
                layout.text.capacity() + layout.glyphs.capacity() * std::mem::size_of::<TextGlyph>()
            })
            .sum()
    }
    pub fn has_coarse_geometry(&self) -> bool {
        self.layouts.iter().any(|(page, result)| {
            let Some(layout) = result.as_ref().ok().and_then(Option::as_ref) else {
                return false;
            };
            let range = match &self.selected {
                Some(span) => span.range(*page, layout.text.len()),
                None => Some(0..layout.text.len()),
            };
            range.is_some_and(|range| {
                layout.glyphs.iter().any(|g| {
                    g.rect.coarse && g.range.start < range.end && g.range.end > range.start
                })
            })
        })
    }

    pub fn clear(&mut self) {
        self.selected = None;
        self.cited_area = None;
        self.drag = None;
        self.message.clear();
        self.cancel_copy();
    }

    pub fn cancel_copy(&mut self) {
        self.copy_cancelled = CancelOnDrop::default();
        self.revision = self.revision.wrapping_add(1);
        self.copying = false;
    }

    pub fn suspend(&mut self) {
        self.pending.clear();
        self.layouts.clear();
        self.links.clear();
        self.drag = None;
        self.message.clear();
        self.cancel_copy();
    }

    pub fn request(&mut self, page: usize) -> (u64, Arc<AtomicBool>) {
        self.next_ticket = self.next_ticket.wrapping_add(1);
        let guard = CancelOnDrop::default();
        let token = Arc::clone(&guard);
        self.pending.insert(page, (self.next_ticket, guard));
        (self.next_ticket, token)
    }

    pub fn accept(
        &mut self,
        page: usize,
        ticket: u64,
        mut result: Result<Option<PageTextLayout>, String>,
    ) -> bool {
        if self
            .pending
            .get(&page)
            .is_none_or(|(current, _)| *current != ticket)
        {
            return false;
        }
        self.pending.remove(&page);
        if let Some(layout) = self.ocr.get(&page) {
            result = Ok(Some(layout.as_ref().clone()));
        }
        let bytes = |layout: &PageTextLayout| {
            layout.text.capacity() + layout.glyphs.capacity() * std::mem::size_of::<TextGlyph>()
        };
        let used = self.cache_bytes();
        if result
            .as_ref()
            .ok()
            .and_then(|r| r.as_ref())
            .is_some_and(|r| used + bytes(r) > LAYOUT_CACHE_BYTES)
        {
            result = Err("Слишком много текста в видимой области. Увеличьте масштаб.".into());
        }
        self.layouts.insert(page, result);
        true
    }

    pub fn retain(&mut self, visible: &Range<usize>) {
        let previous = self.layouts.len();
        self.layouts.retain(|page, _| visible.contains(page));
        self.links.retain(|page, _| visible.contains(page));
        if self.layouts.len() < previous {
            // Freed budget / a changed viewport can make a previously rejected
            // page fit. Retry once after eviction, never on every idle tick.
            self.layouts.retain(|_, result| result.is_ok());
        }
        self.pending.retain(|page, _| visible.contains(page));
    }

    pub fn begin(&mut self, pointer: (f32, f32), anchor: Option<Anchor>) {
        self.clear();
        self.drag = anchor.map(|anchor| Drag {
            origin: pointer,
            pointer,
            anchor,
            moved: false,
        });
    }

    pub fn move_to(&mut self, pointer: (f32, f32), focus: Option<Anchor>) -> bool {
        let Some(drag) = &mut self.drag else {
            return false;
        };
        drag.pointer = pointer;
        drag.moved |= (pointer.0 - drag.origin.0).hypot(pointer.1 - drag.origin.1) >= 3.0;
        if !drag.moved {
            return false;
        }
        let Some(focus) = focus else {
            return false;
        };
        let span = Span::between(&drag.anchor, &focus);
        if self.selected.as_ref() == Some(&span) {
            return false;
        }
        self.selected = Some(span);
        self.cancel_copy();
        self.message.clear();
        true
    }

    pub fn rects(&self, page: usize) -> Vec<TextRect> {
        if let Some((p, rect)) = self.cited_area
            && p == page
            && self.selected.is_none()
        {
            return vec![rect];
        }
        let Some(layout) = self
            .layouts
            .get(&page)
            .and_then(|r| r.as_ref().ok()?.as_ref())
        else {
            return Vec::new();
        };
        let Some(range) = self
            .selected
            .as_ref()
            .and_then(|span| span.range(page, layout.text.len()))
        else {
            return Vec::new();
        };
        let mut rects = Vec::new();
        for glyph in &layout.glyphs {
            if glyph.range.start < range.end && glyph.range.end > range.start {
                push_text_rect_bounded(&mut rects, glyph.rect, usize::MAX);
            }
        }
        rects
    }
}

/// Physical logical-pixel distance, so wide and tall/rotated pages behave alike.
pub fn hit_test(
    layout: &PageTextLayout,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    snap: bool,
) -> Option<Range<usize>> {
    let distance = |glyph: &TextGlyph| {
        let r = glyph.rect;
        let dx = (r.x - x).max(x - r.x - r.width).max(0.0) * width;
        let dy = (r.y - y).max(y - r.y - r.height).max(0.0) * height;
        dx * dx + dy * dy
    };
    let nearest = layout
        .glyphs
        .iter()
        .min_by(|a, b| distance(a).total_cmp(&distance(b)))?;
    (snap || distance(nearest) <= 12.0 * 12.0).then(|| nearest.range.clone())
}

/// At most one page per worker turn. Never copies partial output on failure.
pub struct CopyJob {
    pub ocr: crate::document_reader::OcrPages,
    pub revision: u64,
    pub cancelled: Arc<AtomicBool>,
    span: Span,
    page: usize,
    text: String,
}

impl CopyJob {
    pub fn new(revision: u64, span: Span, cancelled: Arc<AtomicBool>) -> Self {
        Self {
            revision,
            ocr: Default::default(),
            page: span.start.page,
            span,
            cancelled,
            text: String::new(),
        }
    }

    pub fn step(&mut self, reader: &dyn DocumentReader) -> Option<Result<String, String>> {
        if self.cancelled.load(Ordering::Acquire) {
            return Some(Err("Копирование отменено".into()));
        }
        let page = if let Some(layout) = self.ocr.get(&self.page) {
            layout.text.clone()
        } else {
            match reader.selection_text(self.page, &self.cancelled) {
                Ok(text) => text.unwrap_or_default(),
                Err(error) => return Some(Err(error)),
            }
        };
        let Some(range) = self.span.range(self.page, page.len()) else {
            return Some(Err("Неверное выделение".into()));
        };
        let Some(part) = page.get(range) else {
            return Some(Err("Текст страницы изменился. Выделите его ещё раз.".into()));
        };
        let separator = if self.text.is_empty() || part.is_empty() {
            ""
        } else {
            "\n\n"
        };
        if self
            .text
            .len()
            .saturating_add(part.len())
            .saturating_add(separator.len())
            > MAX_COPY_BYTES
        {
            return Some(Err(
                "Выделено больше 4 МиБ текста. Выберите меньший фрагмент.".into(),
            ));
        }
        self.text.push_str(separator);
        self.text.push_str(part);
        if self.page == self.span.end.page {
            return Some(Ok(std::mem::take(&mut self.text)));
        }
        self.page += 1;
        None
    }
}
