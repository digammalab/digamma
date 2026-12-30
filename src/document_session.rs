use crate::document_version::{Advanced, Key, OpenTicket, VersionState};
use crate::document_worker::WorkerResponse;
use crate::format::DocumentFormat;
use crate::{PdfPageRow, ZoomMode, page_layout::PageLayout, raster_cache::RasterCache};
use crate::{document_reader::RenderSize, render_quality::RasterRequest};
use slint::{ModelRc, SharedString};
use std::{collections::HashMap, ops::Range, path::PathBuf, time::Instant};

/// Document state on the UI thread. The worker owns the corresponding PDFium handle.
#[derive(Default)]
pub(crate) struct DocumentSession {
    pub path: PathBuf,
    pub markdown: Option<crate::markdown::State>,
    /// Generation of the Markdown tab displayed beside this book.
    pub side_note: Option<u64>,
    pub restored_on_startup: bool,
    pub resolved_path: PathBuf,
    /// Reserved while the worker verifies the imported PDF and edit baseline.
    pub pending_library_copy: Option<PathBuf>,
    pub generation: u64,
    pub version: VersionState,
    pub format: Option<DocumentFormat>,
    pub pages: ModelRc<PdfPageRow>,
    pub count: usize,
    pub current_page: usize,
    pub zoom_mode: ZoomMode,
    pub zoom_percent: i32,
    pub layout: PageLayout,
    pub layout_key: Option<(f32, Option<f32>, ZoomMode, i32, f32)>,
    pub visible: Range<usize>,
    pub parked_at: Option<Instant>,
    pub jump_to: Option<usize>,
    pub citation: Option<crate::markdown::desk::citation::Target>,
    pub original_scan: bool,
    pub jump_rect: Option<crate::document_reader::TextRect>,
    pub nav: crate::navigation::Nav,
    pub scroll_top: f32,
    pub scroll_x: f32,
    pub restore_scroll: bool,
    pub reading_restore: Option<crate::reading_session::Anchor>,
    pub pending: HashMap<usize, RasterRequest>,
    pub raster_targets: HashMap<usize, RenderSize>,
    pub failed_rasters: HashMap<usize, RenderSize>,
    pub quality_ready_at: Option<Instant>,
    pub next_raster_serial: u64,
    pub cache: RasterCache,
    pub open_started: Option<Instant>,
    timing_after_activation: bool,
    pub first_raster_ready: bool,
    pub open_timing: SharedString,
    pub open_error: Option<String>,
    pub search: crate::search_state::SearchState,
    pub djvu_revision: Option<crate::djvu_ocr::Revision>,
    pub djvu_export: Option<std::sync::mpsc::Receiver<String>>,
    pub ocr_task: Option<crate::ocr_ui::Task>,
    pub ocr_restore_notice: std::cell::Cell<String>,
    pub selection: crate::text_selection::SelectionState,
    pub thumbnails: crate::thumbnails::State,
    pub outline: crate::outline_state::State,
    pub inspector: crate::inspector::State,
    pub margins: crate::margins::State,
    pub editor: crate::edit_state::State,
    pub context: crate::context_menu::State,
    pub prefer_navigation: bool,
}

impl DocumentSession {
    pub fn key(&self) -> Option<Key> {
        self.version.key()
    }
    pub fn ticket(&self) -> OpenTicket {
        self.version.ticket()
    }
    /// One gate for every VIEW payload. Open and commit handshakes mutate the
    /// guard first; per-query/viewport tickets are still checked by their models.
    pub fn accept_response(&mut self, response: &WorkerResponse) -> bool {
        match response {
            WorkerResponse::Opened { key, ticket, .. } => self.version.bind(*ticket, *key),
            WorkerResponse::OpenFailed { ticket, .. } => self.version.fail(*ticket),
            WorkerResponse::Committed { event, sizes } => self.advance_content(*event, sizes),
            WorkerResponse::Stale { operation, .. } => {
                debug_assert!(!operation.is_empty());
                false
            }
            _ => response.key().is_some_and(|key| self.version.accepts(key)),
        }
    }
    pub fn advance_content(
        &mut self,
        event: Advanced,
        sizes: &[Option<crate::document_reader::PageSize>],
    ) -> bool {
        if !self.version.advance(event) {
            return false;
        }
        let added_reply = self
            .editor
            .reply_preview
            .as_ref()
            .filter(|_| self.editor.candidate.is_some())
            .map(|(slot, _)| (self.editor.page.saturating_sub(1) as usize, *slot));
        if self.editor.candidate.is_some() && self.context.committed(event.before) {
            self.margins.enabled = true;
        }
        self.editor.advanced();
        // Cancel before dropping models; queued worker replies cannot repopulate
        // any of these caches because their document key is now obsolete.
        let query = self.search.query.clone();
        self.search.edit(query, sizes.len());
        self.ocr_task = None;
        self.ocr_restore_notice.take();
        self.selection.suspend();
        self.selection = Default::default();
        self.citation = None;
        // Edits, undo and redo invalidate bitmaps, but a page-order draft
        // belongs to the tab and still refers to the same source leaves.
        self.thumbnails.suspend();
        self.thumbnails.last_current = 0;
        if self.thumbnails.order.len() != sizes.len() {
            self.thumbnails.order.clear();
        }
        let outline_showing = self.outline.showing;
        self.outline.suspend();
        self.outline = Default::default();
        self.outline.showing = outline_showing;
        let (inspector_open, comments) = (self.inspector.open, self.inspector.comments);
        self.inspector.suspend();
        self.inspector = Default::default();
        self.margins.invalidate();
        self.inspector.open = inspector_open;
        self.inspector.comments = comments;
        if let Some((page, slot)) = added_reply {
            self.inspector.select_on_read(page, slot);
        }
        self.pending.clear();
        self.raster_targets.clear();
        self.failed_rasters.clear();
        self.quality_ready_at = None;
        self.cache = Default::default();
        self.jump_rect = None;
        self.nav.target = None;
        self.selection.links.clear();
        self.layout_key = None;
        self.count = sizes.len();
        self.current_page = if sizes.is_empty() {
            0
        } else {
            self.current_page.clamp(1, sizes.len())
        };
        self.jump_to = None;
        self.visible = 0..0;
        self.restore_scroll = true;
        self.pages = slint::ModelRc::new(slint::VecModel::from(
            sizes
                .iter()
                .enumerate()
                .map(|(i, size)| crate::blank_row(i, *size))
                .collect::<Vec<_>>(),
        ));
        true
    }
    pub fn suspend_timing(&mut self) {
        self.open_started = None;
    }

    pub fn activate_timing(&mut self, now: Instant) {
        if self.open_timing.is_empty() {
            self.open_started = Some(now);
            self.timing_after_activation = true;
        }
    }

    pub fn restart_timing(&mut self, now: Instant) {
        self.open_started = Some(now);
        self.timing_after_activation = false;
        self.open_timing = Default::default();
    }

    pub fn first_frame_label(&self) -> &'static str {
        if self.timing_after_activation {
            "Первый кадр после выбора"
        } else {
            "Первый кадр"
        }
    }

    pub fn first_raster_label(&self) -> &'static str {
        if self.timing_after_activation {
            "Первый растр после выбора"
        } else {
            "Первый растр"
        }
    }
    pub fn reveal_search_hit(&mut self) {
        if let Some(hit) = self.search.selected.and_then(|i| self.search.hits.get(i)) {
            self.jump_to = Some(hit.page);
            self.jump_rect = hit.rects.first().copied();
        }
    }

    /// Scrolls to the top of a zero-based page on the next layout tick.
    pub fn go_to(&mut self, page: usize) {
        self.jump_to = Some(page);
        self.jump_rect = None;
    }

    pub fn open(path: PathBuf, generation: u64) -> Self {
        let resolved_path = Self::resolve_path(&path);
        Self {
            path,
            djvu_revision: crate::djvu_ocr::revision(&resolved_path),
            resolved_path,
            generation,
            version: VersionState::new(generation),
            zoom_percent: 100,
            open_started: Some(Instant::now()),
            ..Self::default()
        }
    }

    pub fn resolve_path(path: &std::path::Path) -> PathBuf {
        path.canonicalize()
            .or_else(|_| std::path::absolute(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}
