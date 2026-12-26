use crate::{TabRow, document_session::DocumentSession};
use std::path::{Path, PathBuf};

#[derive(Default)]
pub(crate) struct TabManager {
    sessions: Vec<DocumentSession>,
    active: Option<usize>,
    next_generation: u64,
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
        self.next_generation += 1;
        self.active = Some(self.sessions.len());
        self.sessions
            .push(DocumentSession::open(path, self.next_generation));
        self.preferences
            .view
            .apply(self.sessions.last_mut().unwrap());
        self.trim_parked();
        self.next_generation
    }

    pub fn trim_parked(&mut self) {
        let mut left = crate::raster_cache::BUDGET_BYTES;
        let mut parked: Vec<_> = self
            .sessions
            .iter_mut()
            .enumerate()
            .filter(|(index, s)| Some(*index) != self.active && s.cache.bytes() > 0)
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
        self.active = Some(index);
        self.sessions[index].activate_timing(std::time::Instant::now());
        true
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
                && (session.path == path || session.resolved_path == resolved)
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
        if session.markdown.is_some() {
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
        closed.version.close();
        self.active = self.sessions.len().checked_sub(1).map(|last| {
            if index < active {
                active - 1
            } else {
                active.min(last)
            }
        });
        if index == active
            && let Some(session) = self.active_mut()
        {
            session.activate_timing(std::time::Instant::now());
        }
        Some(closed.generation)
    }
}
