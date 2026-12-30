//! Keep the reading and edit sessions on the same PDF when a quote imports
//! it. The PDF owner verifies the copy before the automatic highlight.
use super::*;
use crate::{DocumentFormat, DocumentSession, WorkerRequest, context_menu, document_version::Key};
use std::sync::mpsc::{self, Receiver, TryRecvError};

pub(super) struct Adoption {
    pub(super) key: Key,
    origin: PathBuf,
    copy: PathBuf,
    selection: u64,
}

impl Adoption {
    pub(super) fn plan(
        tabs: &TabManager,
        book: &DocumentSession,
        copy: &Path,
    ) -> Result<Option<Self>, String> {
        if book.format != Some(DocumentFormat::Pdf) || copy == book.resolved_path {
            return Ok(None);
        }
        if book.pending_library_copy.is_some() {
            return Err("Дождитесь подключения PDF из библиотеки.".into());
        }
        if tabs.index_for_path(copy).is_some() {
            return Err(format!(
                "Копия «{}» уже открыта. Выделите текст в её вкладке или закройте её и повторите цитирование.",
                file_name(copy)
            ));
        }
        Ok(Some(Self {
            key: book.key().ok_or("Дождитесь открытия PDF.")?,
            origin: book.resolved_path.clone(),
            copy: copy.to_owned(),
            selection: book.selection.revision,
        }))
    }

    /// Called only after inserting the quote. Even a failed switch must not
    /// invite another insertion or apply a mark to the external file.
    pub(super) fn start(
        self,
        controller: &Controller,
        ui: &AppWindow,
        book: &mut DocumentSession,
        highlight_author: Option<String>,
    ) {
        let (reply, result) = mpsc::channel();
        book.pending_library_copy = Some(self.copy.clone());
        let _ = controller.tx.send(WorkerRequest::AdoptLibraryPdf {
            key: self.key,
            from: self.origin.clone(),
            to: self.copy.clone(),
            reply,
        });
        self.poll(controller.clone(), ui.as_weak(), result, highlight_author);
    }

    fn poll(
        self,
        controller: Controller,
        weak: slint::Weak<AppWindow>,
        result: Receiver<Result<(), String>>,
        highlight_author: Option<String>,
    ) {
        slint::Timer::single_shot(Duration::from_millis(16), move || {
            let Some(ui) = weak.upgrade() else { return };
            let reply = match result.try_recv() {
                Ok(reply) => reply,
                Err(TryRecvError::Empty) => {
                    return self.poll(controller, weak, result, highlight_author);
                }
                Err(TryRecvError::Disconnected) => Err("Поток чтения PDF недоступен.".into()),
            };
            let mut tabs = controller.tabs.borrow_mut();
            let active = tabs
                .active()
                .is_some_and(|s| s.generation == self.key.session);
            let Some(book) = tabs.session_mut(self.key.session).filter(|s| {
                s.pending_library_copy.as_ref() == Some(&self.copy)
                    && s.resolved_path == self.origin
            }) else {
                return;
            };
            book.pending_library_copy = None;
            // A later commit may already have advanced the revision, but an
            // unrelated incarnation must never inherit this path.
            if book
                .key()
                .is_none_or(|key| key.incarnation != self.key.incarnation)
            {
                return;
            }
            if let Err(message) = reply {
                ui.set_status_text(
                    format!("Конспект открыт. Во вкладке остался исходный PDF. {message}").into(),
                );
                ui.set_status_alert(true);
                return;
            }
            library::moved(&self.origin, &self.copy);
            library::remember(&self.copy);
            book.path = self.copy.clone();
            book.resolved_path = self.copy;
            book.inspector.dirty = true;
            if active
                && let Some(author) = highlight_author
                && book.key() == Some(self.key)
                && book.selection.revision == self.selection
                && book.selection.selected.is_some()
                && let Err(reason) =
                    context_menu::tools::highlight_quote(book, &ui, author, &controller.tx)
            {
                ui.set_status_text(format!("Цитата сохранена. {reason}").into());
                ui.set_status_alert(true);
            }
            crate::show_tab_strip(&ui, &tabs);
        });
    }
}
