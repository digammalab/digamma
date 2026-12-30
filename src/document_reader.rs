use crate::format::DocumentFormat;
use std::{ops::Range, sync::atomic::AtomicBool, time::Duration};
use unicode_segmentation::UnicodeSegmentation;

pub const MAX_SELECTION_TEXT_BYTES: usize = 1024 * 1024;
pub const MAX_SELECTION_GLYPHS: usize = 50_000;

/// Owned, verified correspondence between UTF-8 text and visible glyphs/OCR zones.
#[derive(Clone, Debug)]
pub struct TextGlyph {
    pub range: Range<usize>,
    pub rect: TextRect,
}

#[derive(Clone, Debug)]
#[allow(
    dead_code,
    reason = "Standalone render/text probes do not consume selection maps"
)]
pub struct PageTextLayout {
    pub text: String,
    pub glyphs: Vec<TextGlyph>,
}

pub type OcrPages = std::collections::BTreeMap<usize, std::sync::Arc<PageTextLayout>>;

impl PageTextLayout {
    #[allow(dead_code, reason = "Standalone render probes do not select text")]
    pub fn new(text: String, mut glyphs: Vec<TextGlyph>) -> Result<Self, String> {
        if text.len() > MAX_SELECTION_TEXT_BYTES || glyphs.len() > MAX_SELECTION_GLYPHS {
            return Err("Текстовая страница слишком сложна для выделения".into());
        }
        // Combining marks and emoji sequences must never be copied in pieces.
        let mut starts = text.grapheme_indices(true).peekable();
        let mut ends = text.grapheme_indices(true).peekable();
        let mut start_cluster = starts.next();
        let mut end_cluster = ends.next();
        let mut previous_end = 0;
        for glyph in &mut glyphs {
            if glyph.range.start < previous_end
                || glyph.range.start >= glyph.range.end
                || !text.is_char_boundary(glyph.range.start)
                || !text.is_char_boundary(glyph.range.end)
            {
                return Err("Неверное соответствие текста и координат страницы".into());
            }
            previous_end = glyph.range.end;
            while starts
                .peek()
                .is_some_and(|(offset, _)| *offset <= glyph.range.start)
            {
                start_cluster = starts.next();
            }
            while ends
                .peek()
                .is_some_and(|(offset, _)| *offset < glyph.range.end)
            {
                end_cluster = ends.next();
            }
            if let (Some((start, _)), Some((end, grapheme))) = (start_cluster, end_cluster) {
                // Expand both ends. A Word zone must retain its complete text,
                // whereas a combining mark expands to its surrounding grapheme.
                glyph.range = start..end + grapheme.len();
            }
        }
        let mut lines = Vec::new();
        for glyph in &glyphs {
            push_text_rect_bounded(&mut lines, glyph.rect, 4097);
            if lines.len() > 4096 {
                return Err("Слишком сложное расположение текста для выделения".into());
            }
        }
        Ok(Self { text, glyphs })
    }
}

/// Top-left coordinates relative to the displayed page image (0..1).
/// Native rotation, page crop and origin conversion are already applied.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TextRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    /// OCR word/group zone precision rather than individual glyph bounds.
    pub coarse: bool,
}

impl TextRect {
    pub fn clipped(x: f32, y: f32, width: f32, height: f32) -> Option<Self> {
        if ![x, y, width, height].into_iter().all(f32::is_finite) || width <= 0.0 || height <= 0.0 {
            return None;
        }
        let right = (x + width).clamp(0.0, 1.0);
        let bottom = (y + height).clamp(0.0, 1.0);
        let x = x.clamp(0.0, 1.0);
        let y = y.clamp(0.0, 1.0);
        (right > x && bottom > y).then_some(Self {
            x,
            y,
            width: right - x,
            height: bottom - y,
            coarse: false,
        })
    }
}

/// Merge neighbouring glyphs on the same horizontal/vertical line, never
/// bridge distant columns or lines. Bounds remain normalized and clipped.
pub fn push_text_rect(rects: &mut Vec<TextRect>, rect: TextRect) {
    push_text_rect_bounded(rects, rect, 256);
}

pub fn push_text_rect_bounded(rects: &mut Vec<TextRect>, rect: TextRect, limit: usize) {
    if let Some(last) = rects.last_mut() {
        let overlap_x = (last.x + last.width).min(rect.x + rect.width) - last.x.max(rect.x);
        let overlap_y = (last.y + last.height).min(rect.y + rect.height) - last.y.max(rect.y);
        let gap_x = (last.x.max(rect.x) - (last.x + last.width).min(rect.x + rect.width)).max(0.0);
        let gap_y =
            (last.y.max(rect.y) - (last.y + last.height).min(rect.y + rect.height)).max(0.0);
        // Compare against the larger cross-axis extent. Using the smaller
        // width lets a complete horizontal line absorb the next line as if
        // it were a vertical glyph stream (and paint the whole paragraph).
        // Two similarly wide OCR zones can overlap in X even across separate
        // lines. Limit the gap by the shorter dimension as well.
        let w = last.width.max(rect.width);
        let h = last.height.max(rect.height);
        let gap_limit = w.min(h) * 0.6;
        if (overlap_y >= h * 0.6 && gap_x <= gap_limit)
            || (overlap_x >= w * 0.6 && gap_y <= gap_limit)
        {
            let right = (last.x + last.width).max(rect.x + rect.width);
            let bottom = (last.y + last.height).max(rect.y + rect.height);
            last.x = last.x.min(rect.x);
            last.y = last.y.min(rect.y);
            last.width = right - last.x;
            last.height = bottom - last.y;
            last.coarse |= rect.coarse;
            return;
        }
    }
    // A query has at most 256 scalars. Bound pathological zone/glyph streams.
    if rects.len() < limit {
        rects.push(rect);
    }
}

/// Display dimensions in document points. Rotation is already applied.
#[derive(Clone, Copy, Debug)]
pub struct PageSize {
    pub width: f32,
    pub height: f32,
}

pub const MAX_RASTER_BYTES: usize = 32 * 1024 * 1024;
pub const MAX_RASTER_EDGE: u32 = 8192;

/// Display-oriented output dimensions. Each decoder validates before allocating.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RenderSize {
    pub width: u32,
    pub height: u32,
}

impl RenderSize {
    pub fn validate(self) -> Result<(), String> {
        if self.width == 0
            || self.height == 0
            || self.width > MAX_RASTER_EDGE
            || self.height > MAX_RASTER_EDGE
            || u64::from(self.width) * u64::from(self.height) * 4 > MAX_RASTER_BYTES as u64
        {
            Err("Разрешение страницы превышает допустимый размер".into())
        } else {
            Ok(())
        }
    }
}

/// Owned pixels passed from the document worker to the UI.
pub struct RenderedPage {
    pub rgba: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub elapsed: Duration,
}

/// Bounds for owned navigation metadata passed from the document worker.
pub const MAX_OUTLINE_NODES: usize = 4096;
pub const MAX_OUTLINE_DEPTH: usize = 32;
const MAX_OUTLINE_TITLE_BYTES: usize = 512 * 1024;

#[derive(Clone, Debug, Default)]
#[allow(
    dead_code,
    reason = "Raster/text-only probes do not consume navigation metadata"
)]
pub struct DocumentOutline {
    pub nodes: Vec<OutlineNode>,
    pub limited: bool,
}

#[derive(Clone, Debug)]
#[allow(
    dead_code,
    reason = "Raster/text-only probes do not consume navigation metadata"
)]
pub struct OutlineNode {
    pub title: String,
    pub parent: Option<usize>,
    /// A validated zero-based page in this document. No external action is run.
    pub page: Option<usize>,
}

#[derive(Default)]
pub struct OutlineBuilder {
    pub outline: DocumentOutline,
    title_bytes: usize,
}
impl OutlineBuilder {
    pub fn push(
        &mut self,
        title: &str,
        parent: Option<usize>,
        page: Option<usize>,
        depth: usize,
    ) -> Option<usize> {
        if self.outline.nodes.len() == MAX_OUTLINE_NODES
            || depth > MAX_OUTLINE_DEPTH
            || parent.is_some_and(|index| index >= self.outline.nodes.len())
        {
            self.outline.limited = true;
            return None;
        }
        let mut value = String::new();
        let mut consumed = 0;
        for ch in title.chars().take(256) {
            let ch = if ch.is_control() { ' ' } else { ch };
            consumed += 1;
            value.push(ch);
        }
        if title.chars().nth(consumed).is_some() {
            self.outline.limited = true;
        }
        let value = value.trim();
        let value = if value.is_empty() {
            "Без названия"
        } else {
            value
        };
        if self.title_bytes + value.len() > MAX_OUTLINE_TITLE_BYTES {
            self.outline.limited = true;
            return None;
        }
        self.title_bytes += value.len();
        let index = self.outline.nodes.len();
        self.outline.nodes.push(OutlineNode {
            title: value.into(),
            parent,
            page,
        });
        Some(index)
    }
}

/// Bounded, owned inspection data. Native decoding can allocate before these
/// limits apply; these are output budgets, not process-memory limits.
#[derive(Clone, Debug, Default)]
#[allow(
    dead_code,
    reason = "Raster/text probes do not display document properties"
)]
pub struct DocumentMetadata {
    pub fields: Vec<(&'static str, String)>,
    pub file_bytes: Option<u64>,
    pub limited: bool,
}

#[derive(Clone, Debug)]
#[allow(dead_code, reason = "Legacy reader probes do not consume annotations")]
pub struct AnnotationRecord {
    pub page: usize,
    pub source_index: usize,
    pub source_count: usize,
    pub relation: paperflow_edit::replies::Relation,
    pub kind: &'static str,
    pub author: String,
    pub contents: String,
    pub created: String,
    pub modified: String,
    pub rect: Option<TextRect>,
}
impl AnnotationRecord {
    pub fn text_bytes(&self) -> usize {
        self.author.len() + self.contents.len() + self.created.len() + self.modified.len()
    }
}

#[derive(Debug, Default)]
pub struct PageAnnotations {
    pub records: Vec<AnnotationRecord>,
    pub limited: bool,
    /// At least one unreadable entry was skipped; the remaining records survive.
    pub had_errors: bool,
}

/// Normalize unsafe control characters while preserving text paragraphs and
/// UTF-8 boundaries. The flag reports any omitted text, not normalization.
pub fn inspection_text(value: &str, max_bytes: usize, multiline: bool) -> (String, bool) {
    let mut result = String::new();
    let mut limited = false;
    for ch in value.chars() {
        let ch = if ch.is_control() && !(multiline && matches!(ch, '\n' | '\t')) {
            ' '
        } else {
            ch
        };
        if result.len() + ch.len_utf8() > max_bytes {
            limited = true;
            break;
        }
        result.push(ch);
    }
    (result.trim().to_owned(), limited)
}

#[derive(Clone, Debug, PartialEq)]
pub enum LinkTarget {
    /// Zero-based page and, when known, a normalized distance from its top.
    Page { page: usize, top: Option<f32> },
    /// Untrusted text from the document.
    Uri(String),
}

#[derive(Clone, Debug)]
pub struct PageLink {
    pub rect: TextRect,
    pub target: LinkTarget,
}

/// Implementations and their native resources stay on the document worker thread.
pub trait DocumentReader {
    /// Actual decoder format, independent of the path extension.
    fn format(&self) -> DocumentFormat;
    fn page_count(&self) -> Result<usize, String>;
    fn page_sizes(&self) -> Vec<Option<PageSize>>;
    #[allow(dead_code, reason = "Standalone raster/text probes need no properties")]
    fn metadata(&self, cancelled: &AtomicBool) -> Result<DocumentMetadata, String> {
        if cancelled.load(std::sync::atomic::Ordering::Acquire) {
            Err("Чтение свойств отменено".into())
        } else {
            Ok(DocumentMetadata::default())
        }
    }
    #[allow(
        dead_code,
        reason = "Standalone raster/text probes need no annotations"
    )]
    fn annotations_page(
        &self,
        _page: usize,
        _max_records: usize,
        _text_budget: usize,
        _cancelled: &AtomicBool,
    ) -> Result<PageAnnotations, String> {
        Err("Комментарии доступны только для PDF".into())
    }
    #[allow(dead_code, reason = "Standalone raster/text probes need no outline")]
    fn outline(&self, _cancelled: &AtomicBool) -> Result<DocumentOutline, String> {
        Ok(DocumentOutline::default())
    }
    #[allow(
        dead_code,
        reason = "Legacy preview API used by standalone probes and decoder tests"
    )]
    fn render_page(&self, index: usize) -> Result<RenderedPage, String>;
    #[allow(
        dead_code,
        reason = "Standalone reader probes may request only legacy previews"
    )]
    fn render_page_at(&self, _index: usize, _size: RenderSize) -> Result<RenderedPage, String> {
        Err("Рендер с заданным разрешением не поддерживается".into())
    }
    /// Native page without viewer overlays or annotations.
    fn render_for_ocr(&self, index: usize, size: RenderSize) -> Result<RenderedPage, String> {
        self.render_page_at(index, size)
    }
    fn render_smoothed(&self, index: usize, size: RenderSize) -> Result<RenderedPage, String> {
        self.render_page_at(index, size)
    }
    /// Only the worker can supply the exact immutable PDF revision being viewed.
    #[allow(dead_code, reason = "Standalone probes need no worker snapshots")]
    fn render_view(
        &self,
        index: usize,
        size: RenderSize,
        _source: Option<(&[u8], &pdfium_render::prelude::Pdfium)>,
    ) -> Result<RenderedPage, String> {
        self.render_page_at(index, size)
    }
    /// Owned UTF-8 text in the decoder's reading order; does not render images.
    /// None means no exposed text on this page, not on the whole document.
    /// Some may be empty. Whitespace and Unicode are not normalized here.
    #[allow(
        dead_code,
        reason = "Some standalone render-only examples do not consume text"
    )]
    fn page_text(&self, index: usize) -> Result<Option<String>, String>;

    /// Copy uses the same offsets as selection, even for separately painted math layers.
    #[allow(dead_code, reason = "Render-only probes do not copy selection")]
    fn selection_text(
        &self,
        index: usize,
        _cancelled: &AtomicBool,
    ) -> Result<Option<String>, String> {
        self.page_text(index)
    }

    #[allow(dead_code, reason = "Standalone render/text probes do not select text")]
    fn page_text_layout(
        &self,
        _index: usize,
        _cancelled: &AtomicBool,
    ) -> Result<Option<PageTextLayout>, String> {
        Ok(None)
    }

    #[allow(dead_code, reason = "Render/text-only probes do not follow links")]
    fn page_links(&self, _index: usize, _cancelled: &AtomicBool) -> Vec<PageLink> {
        Vec::new()
    }

    /// Rectangles for ordered, non-overlapping original UTF-8 ranges in text.
    /// Empty rectangles mean unavailable geometry; never estimate word positions.
    /// The caller discards all output when cancelled. No rasterization or native
    /// handles cross threads. Default supports readers without coordinate data.
    #[allow(
        dead_code,
        reason = "Render/text-only examples need no highlight geometry"
    )]
    fn page_highlights(
        &self,
        _index: usize,
        _text: &str,
        ranges: &[Range<usize>],
        _cancelled: &AtomicBool,
    ) -> Result<Vec<Vec<TextRect>>, String> {
        Ok(vec![Vec::new(); ranges.len()])
    }
}
