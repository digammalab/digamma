use crate::{TabRow, document_session::DocumentSession};
use std::path::{Path, PathBuf};

mod restore;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Comparison {
    pub generation: u64,
}

#[derive(Default)]
pub(crate) struct TabManager {
    sessions: Vec<DocumentSession>,
    active: Option<usize>,
    comparison: Option<Comparison>,
    next_generation: u64,
    deferred_books: Vec<u64>,
    opening_book: Option<u64>,
    restore_frame_wait: Option<(u64, std::time::Instant)>,
    pub preferences: crate::settings::Preferences,
}

impl TabManager {
    pub fn with_preferences(preferences: crate::settings::Preferences) -> Self {
        Self {
            preferences,
            ..Self::default()
        }
    }
    pub fn open(&mut self, path: PathBuf) -> u64 {
        self.capture_preferences();
        self.active = Some(self.sessions.len());
        self.push_session(path);
        self.trim_parked();
        self.next_generation
    }

    fn push_session(&mut self, path: PathBuf) {
        self.next_generation += 1;
        self.sessions
            .push(DocumentSession::open(path, self.next_generation));
        self.preferences
            .view
            .apply(self.sessions.last_mut().unwrap());
    }

    /// Keep the PDF active so its viewport, worker and selection stay live.
    pub fn add_note_tab(&mut self, path: PathBuf) -> &mut DocumentSession {
        self.push_session(path);
        self.sessions.last_mut().unwrap()
    }

    pub fn shown_note_index(&self) -> Option<usize> {
        let s = self.active()?;
        if s.markdown.is_some() {
            return self.active;
        }
        let index = self.index_for_generation(s.side_note?)?;
        self.sessions[index].markdown.as_ref()?;
        Some(index)
    }

    pub fn shown_note(&self) -> Option<&DocumentSession> {
        self.session_at(self.shown_note_index()?)
    }

    pub fn shown_note_mut(&mut self) -> Option<&mut DocumentSession> {
        let index = self.shown_note_index()?;
        self.sessions.get_mut(index)
    }

    pub fn trim_parked(&mut self) {
        let pinned = self.comparison.map(|c| c.generation);
        let mut left = crate::raster_cache::BUDGET_BYTES;
        let mut parked: Vec<_> = self
            .sessions
            .iter_mut()
            .enumerate()
            .filter(|(index, s)| {
                Some(*index) != self.active && Some(s.generation) != pinned && s.cache.bytes() > 0
            })
            .map(|(_, s)| s)
            .collect();
        parked.sort_unstable_by_key(|s| std::cmp::Reverse(s.parked_at));
        for session in parked {
            for index in session.cache.park(&session.visible, &mut left) {
                crate::clear_raster(&session.pages, index);
            }
            session.first_raster_ready = session.cache.bytes() > 0;
        }
    }

    pub fn capture_preferences(&mut self) {
        if let Some(session) = self.active().filter(|s| s.count > 0) {
            self.preferences.view = crate::settings::View::capture(session);
        }
    }

    pub fn select(&mut self, index: usize) -> bool {
        if index >= self.sessions.len() || self.active == Some(index) {
            return false;
        }
        if let Some(view) = self.comparison {
            if self.sessions[index].generation == view.generation {
                // Exchange roles without reopening the files or copying their drafts.
                self.comparison = self.active().map(|session| Comparison {
                    generation: session.generation,
                });
                self.sessions[index].side_note = None;
            } else if self.sessions[index].side_note.is_some() {
                // A book with a linked notebook already owns a second pane.
                self.end_comparison();
            }
        }
        self.active = Some(index);
        self.sessions[index].activate_timing(std::time::Instant::now());
        true
    }

    pub fn comparison(&self) -> Option<Comparison> {
        self.comparison
    }

    /// The context menu targets the clicked tab. On the active tab the
    /// current pair is kept, or the preceding neighbour is picked.
    pub fn compare(&mut self, index: usize) -> bool {
        let Some(active) = self.active else {
            return false;
        };
        let target = if index == active {
            self.comparison
                .and_then(|view| self.index_for_generation(view.generation))
                .or_else(|| self.adjacent_index(true))
        } else {
            Some(index)
        };
        let Some(target) = target.filter(|&i| i < self.len()) else {
            return false;
        };
        let generation = self.sessions[target].generation;
        if !self
            .comparison
            .is_some_and(|view| view.generation == generation)
        {
            self.end_comparison();
            self.sessions[target].restore_scroll = true;
        }
        self.sessions[active].side_note = None;
        self.comparison = Some(Comparison { generation });
        true
    }

    pub fn end_comparison(&mut self) {
        if let Some(view) = self.comparison.take()
            && let Some(s) = self.session_mut(view.generation)
        {
            s.restore_scroll = true;
            s.pending.clear();
            s.raster_targets.clear();
            s.parked_at = Some(std::time::Instant::now());
            self.trim_parked();
        }
    }

    /// Move the entire session, preserving the active document and worker identities.
    pub fn move_tab(&mut self, from: usize, to: usize) -> bool {
        if from == to || from >= self.len() || to >= self.len() {
            return false;
        }
        let active = self.active().map(|s| s.generation);
        let session = self.sessions.remove(from);
        self.sessions.insert(to, session);
        self.active = active.and_then(|id| self.index_for_generation(id));
        true
    }

    pub fn index_for_path(&self, path: &Path) -> Option<usize> {
        let resolved = DocumentSession::resolve_path(path);
        self.sessions.iter().position(|session| {
            !session.markdown.as_ref().is_some_and(|n| n.untitled())
                && (session.path == path
                    || session.resolved_path == resolved
                    || session.pending_library_copy.as_ref() == Some(&resolved))
        })
    }

    pub fn adjacent_index(&self, backwards: bool) -> Option<usize> {
        let index = self.active?;
        let count = self.sessions.len();
        if count < 2 {
            return None;
        }
        Some(if backwards {
            index.checked_sub(1).unwrap_or(count - 1)
        } else {
            (index + 1) % count
        })
    }

    pub fn session_mut(&mut self, generation: u64) -> Option<&mut DocumentSession> {
        self.sessions
            .iter_mut()
            .find(|session| session.generation == generation)
    }

    pub fn active(&self) -> Option<&DocumentSession> {
        self.active.map(|index| &self.sessions[index])
    }

    pub fn active_mut(&mut self) -> Option<&mut DocumentSession> {
        self.active.map(|index| &mut self.sessions[index])
    }

    pub fn sessions_mut(&mut self) -> impl Iterator<Item = &mut DocumentSession> {
        self.sessions.iter_mut()
    }

    pub fn rows(&self) -> Vec<TabRow> {
        self.sessions
            .iter()
            .enumerate()
            .map(|(index, session)| TabRow {
                kind: if session.markdown.is_some() {
                    crate::DocumentIcon::Markdown
                } else {
                    crate::library::document_icon(&session.path)
                },
                symbol: crate::library::desk(|d| {
                    d.icons
                        .get(session.resolved_path.to_string_lossy().as_ref())
                        .cloned()
                        .unwrap_or_default()
                })
                .into(),
                title: format!(
                    "{}{}",
                    session
                        .path
                        .file_name()
                        .unwrap_or(session.path.as_os_str())
                        .to_string_lossy(),
                    if session.editor.dirty || session.markdown.as_ref().is_some_and(|n| n.dirty())
                    {
                        " *"
                    } else {
                        ""
                    }
                )
                .into(),
                active: self.active == Some(index),
                dirty: session.editor.dirty || session.markdown.as_ref().is_some_and(|n| n.dirty()),
            })
            .collect()
    }

    pub fn len(&self) -> usize {
        self.sessions.len()
    }
    pub fn active_index(&self) -> Option<usize> {
        self.active
    }
    pub fn has_unsaved_edits(&self) -> bool {
        self.sessions.iter().any(|s| {
            s.editor.at_risk()
                || s.context.at_risk()
                || s.markdown.as_ref().is_some_and(|n| n.dirty())
        })
    }
    pub fn index_for_generation(&self, generation: u64) -> Option<usize> {
        self.sessions
            .iter()
            .position(|s| s.generation == generation)
    }
    pub fn session_at(&self, index: usize) -> Option<&DocumentSession> {
        self.sessions.get(index)
    }
    pub fn close_target(&self, index: usize) -> Option<crate::document_worker::WorkerRequest> {
        let session = self.sessions.get(index)?;
        if session.markdown.is_some() || self.deferred_books.contains(&session.generation) {
            return None;
        }
        Some(match session.key() {
            Some(key) => crate::document_worker::WorkerRequest::Close { key },
            None => crate::document_worker::WorkerRequest::AbortOpen {
                ticket: session.ticket(),
            },
        })
    }

    pub fn close(&mut self, index: usize) -> Option<u64> {
        self.capture_preferences();
        let active = self.active?;
        self.sessions.get(index)?;
        let mut closed = self.sessions.remove(index);
        self.deferred_books.retain(|&id| id != closed.generation);
        if let Some(note) = &mut closed.markdown {
            note.discard_draft();
        }
        let mut fallback = None;
        if let Some(view) = self.comparison {
            if index == active {
                fallback = self.index_for_generation(view.generation);
                self.comparison = None;
            } else if closed.generation == view.generation {
                self.comparison = None;
            }
        }
        for session in &mut self.sessions {
            if session.side_note == Some(closed.generation) {
                session.side_note = None;
            }
        }
        closed.version.close();
        self.active = fallback.or_else(|| {
            self.sessions.len().checked_sub(1).map(|last| {
                if index < active {
                    active - 1
                } else {
                    active.min(last)
                }
            })
        });
        if index == active
            && let Some(session) = self.active_mut()
        {
            session.activate_timing(std::time::Instant::now());
        }
        Some(closed.generation)
    }
}
