use super::TabManager;
use crate::{document_worker::WorkerRequest, reading_session::Bookmark};
use slint::Model;
use std::{
    path::Path,
    sync::mpsc::Sender,
    time::{Duration, Instant},
};

const FRAME_GRACE: Duration = Duration::from_secs(2);

impl TabManager {
    /// Reserve books in saved order without activating them or opening worker
    /// handles. Markdown already has a live tab by the time we apply its view.
    pub fn restore_tab(&mut self, bookmark: &Bookmark) -> usize {
        let path = Path::new(&bookmark.path);
        let index = self.index_for_path(path).unwrap_or_else(|| {
            self.push_session(path.to_owned());
            self.deferred_books.push(self.next_generation);
            self.sessions.len() - 1
        });
        let session = &mut self.sessions[index];
        session.restored_on_startup = true;
        bookmark.view.apply(session);
        session.reading_restore = Some(bookmark.anchor);
        index
    }

    fn wait_for_active_frame(&mut self, reports_frames: bool, now: Instant) -> bool {
        let Some(s) = self.active() else {
            return false;
        };
        // AfterRendering consumes open_started only after a visible
        // raster. On software renderers the accepted raster is the signal.
        if s.markdown.is_some()
            || s.open_error.is_some()
            || (s.first_raster_ready && (!reports_frames || s.open_started.is_none()))
        {
            return false;
        }
        if s.format.is_none() || (!s.first_raster_ready && !s.pending.is_empty()) {
            // Never time out the worker while it reads or renders a slow book.
            self.restore_frame_wait = None;
            return true;
        }
        if !s.visible.is_empty()
            && s.visible.clone().all(|index| {
                s.pages
                    .row_data(index)
                    .is_some_and(|row| !row.error.is_empty())
            })
        {
            return false;
        }
        // A minimized window can lack a viewport or stop reporting frames.
        // Start this bound only after worker progress, never at process launch.
        let id = s.generation;
        if let Some((generation, since)) = self.restore_frame_wait
            && generation == id
        {
            return now.duration_since(since) < FRAME_GRACE;
        }
        self.restore_frame_wait = Some((id, now));
        true
    }

    /// Keep at most one restore request in the FIFO worker. Reconsider the
    /// active generation after every reply, including failures and tab moves.
    pub fn advance_restore(&mut self, sender: &Sender<WorkerRequest>, reports_frames: bool) {
        if self.deferred_books.is_empty() {
            return;
        }
        if let Some(id) = self.opening_book
            && let Some(s) = self.session_mut(id)
            && s.format.is_none()
            && s.open_error.is_none()
        {
            return;
        }
        let selected = self.active().and_then(|s| {
            self.deferred_books
                .iter()
                .position(|&book| book == s.generation)
        });
        let index = if let Some(i) = selected {
            self.restore_frame_wait = None;
            i
        } else {
            if self.wait_for_active_frame(reports_frames, Instant::now()) {
                return;
            }
            self.comparison()
                .and_then(|c| {
                    self.deferred_books
                        .iter()
                        .position(|&book| book == c.generation)
                })
                .unwrap_or(0)
        };
        let generation = self.deferred_books.remove(index);
        self.opening_book = Some(generation);
        let session = self.session_mut(generation).expect("reserved book");
        let request = WorkerRequest::Open {
            path: session.path.clone(),
            ticket: session.ticket(),
        };
        if sender.send(request).is_err() {
            session.open_error = Some("Поток чтения документов недоступен".into());
        }
    }
}
