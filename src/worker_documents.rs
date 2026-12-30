//! Readers and edit snapshots owned by the existing document worker.
use crate::{
    document_engine::DocumentEngine, document_reader::DocumentReader, document_version::OpenTicket,
    format::DocumentFormat,
};
use paperflow_edit::{
    Error, Result,
    session::{self, Candidate, Direction, Key, ObjectToken},
};
use std::{
    collections::HashMap,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::{Arc, atomic::AtomicBool},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum SaveMode {
    // A copy is the normal save target outside a library.
    Copy,
    // Export without committing edits to the open library book.
    Detached,
    // Only the engine's bound source may be replaced, never a UI-supplied path.
    Library,
}

/// Owned protocol shared by the nonblocking editor UI and native acceptance.
#[allow(
    dead_code,
    reason = "Some diagnostic commands are only constructed by native acceptance"
)]
pub enum EditCommand {
    Begin {
        key: Key,
        cancel: Arc<AtomicBool>,
    },
    Catalog {
        key: Key,
        page: u32,
        cancel: Arc<AtomicBool>,
    },
    Paragraphs {
        key: Key,
        page: u32,
        correction: bool,
        size: crate::document_reader::PageSize,
        ocr: Option<Arc<crate::document_reader::PageTextLayout>>,
        cancel: Arc<AtomicBool>,
    },
    ParagraphBackground {
        mask: paperflow_edit::paragraph::Mask,
        size: (u16, u16),
        cancel: Arc<AtomicBool>,
    },
    ParagraphProof {
        edit: paperflow_edit::paragraph::Edit,
        size: (u16, u16),
        cancel: Arc<AtomicBool>,
    },
    ParagraphEdit {
        edit: paperflow_edit::paragraph::Edit,
        cancel: Arc<AtomicBool>,
    },
    EditableCatalog {
        key: Key,
        page: u32,
        cancel: Arc<AtomicBool>,
    },
    Assess {
        token: ObjectToken,
        expected: String,
        cancel: Arc<AtomicBool>,
    },
    Prepare {
        token: ObjectToken,
        expected: String,
        replacement: String,
        cancel: Arc<AtomicBool>,
    },
    PrepareAnnotation {
        key: Key,
        mark: paperflow_edit::annotation::Mark,
        cancel: Arc<AtomicBool>,
    },
    AnnotationAt {
        key: Key,
        page: u32,
        point: [f32; 2],
        tolerance: f32,
        cancel: Arc<AtomicBool>,
    },
    Annotation {
        key: Key,
        page: u32,
        index: usize,
        cancel: Arc<AtomicBool>,
    },
    UpdateAnnotation {
        change: paperflow_edit::annotation::Change,
        cancel: Arc<AtomicBool>,
    },
    RemoveAnnotation {
        token: paperflow_edit::annotation::Token,
        cancel: Arc<AtomicBool>,
    },
    FormatOptions {
        token: ObjectToken,
        expected: String,
        cancel: Arc<AtomicBool>,
    },
    PrepareFormatted {
        token: ObjectToken,
        expected: String,
        replacement: String,
        style: paperflow_edit::formatting::Style,
        cancel: Arc<AtomicBool>,
    },
    Preview {
        candidate: Candidate,
        page: u32,
        size: (u16, u16),
        cancel: Arc<AtomicBool>,
    },
    Commit {
        candidate: Candidate,
        cancel: Arc<AtomicBool>,
    },
    History {
        key: Key,
        direction: Direction,
        cancel: Arc<AtomicBool>,
    },
    Discard {
        candidate: Candidate,
    },
    Summary {
        key: Key,
    },
    ExportCopy {
        key: Key,
        output: PathBuf,
        cancel: Arc<AtomicBool>,
    },
    Save {
        key: Key,
        mode: SaveMode,
        path: PathBuf,
        cancel: Arc<AtomicBool>,
    },
    CurrentText {
        key: Key,
        page: usize,
    },
    Stats,
}
impl EditCommand {
    /// Identify the affected session even if dispatch unwinds before replying.
    pub fn document_key(&self) -> Option<Key> {
        Some(match self {
            Self::Begin { key, .. }
            | Self::Catalog { key, .. }
            | Self::Paragraphs { key, .. }
            | Self::EditableCatalog { key, .. }
            | Self::PrepareAnnotation { key, .. }
            | Self::AnnotationAt { key, .. }
            | Self::Annotation { key, .. }
            | Self::History { key, .. }
            | Self::Summary { key }
            | Self::ExportCopy { key, .. }
            | Self::Save { key, .. }
            | Self::CurrentText { key, .. } => *key,
            Self::ParagraphBackground { mask, .. } => mask.token().key,
            Self::ParagraphProof { edit, .. } | Self::ParagraphEdit { edit, .. } => edit.token.key,
            Self::Assess { token, .. }
            | Self::Prepare { token, .. }
            | Self::FormatOptions { token, .. }
            | Self::PrepareFormatted { token, .. } => token.key,
            Self::UpdateAnnotation { change, .. } => change.token.key,
            Self::RemoveAnnotation { token, .. } => token.key,
            Self::Preview { candidate, .. }
            | Self::Commit { candidate, .. }
            | Self::Discard { candidate } => candidate.base,
            Self::Stats => return None,
        })
    }
}
#[allow(
    dead_code,
    reason = "Some diagnostic replies are only consumed by native acceptance"
)]
pub enum EditResult {
    Bound(session::Summary),
    Catalog(Vec<session::Entry>),
    Paragraphs(paperflow_edit::paragraph::Catalog),
    ParagraphBackground(ObjectToken, session::Frame),
    ParagraphProof(
        (
            session::Frame,
            Option<paperflow_edit::paragraph::ProofLayout>,
        ),
    ),
    Assessed(ObjectToken),
    Annotation(paperflow_edit::annotation::Entry),
    FontChoices {
        token: ObjectToken,
        fonts: Vec<paperflow_edit::formatting::FontChoice>,
    },
    Prepared(Candidate),
    Preview(session::Frame),
    Committed(session::Advanced),
    Discarded,
    Summary(session::Summary),
    Exported(session::CopyReceipt),
    Saved(session::SaveReceipt),
    Text(String),
    Stats {
        documents: usize,
        edit_sessions: usize,
        snapshot_bytes: usize,
        owner_thread: String,
        native_prepare_entries: u64,
    },
}

struct Entry<'a> {
    reader: Box<dyn DocumentReader + 'a>,
    replies: std::cell::OnceCell<Option<paperflow_edit::replies::Index>>,
    path: PathBuf,
    /// Before Begin, this Arc and the PDFium cursor share one VIEW snapshot.
    /// Begin transfers this ownership to the ledger without copying bytes.
    backing: Option<Arc<[u8]>>,
    edit_unavailable: Option<&'static str>,
    key: Key,
    bound: bool,
    ticket: OpenTicket,
}
pub struct Documents<'a> {
    entries: HashMap<u64, Entry<'a>>,
    edit: Option<session::Engine<'a>>,
    engine: &'a DocumentEngine,
    next_readonly_incarnation: u64,
}
impl<'a> Documents<'a> {
    pub fn new(engine: &'a DocumentEngine) -> Self {
        Self {
            entries: HashMap::new(),
            edit: engine.pdfium().ok().map(session::Engine::new),
            engine,
            next_readonly_incarnation: 1,
        }
    }
    pub fn len(&self) -> usize {
        self.entries.len()
    }
    pub fn get(&self, id: &u64) -> Option<&(dyn DocumentReader + 'a)> {
        self.entries.get(id).map(|entry| &*entry.reader)
    }
    pub fn key(&self, id: u64) -> Option<Key> {
        self.entries.get(&id).map(|entry| entry.key)
    }
    pub fn keys(&self) -> Vec<Key> {
        self.entries.values().map(|e| e.key).collect()
    }
    pub fn accepts(&self, key: Key) -> bool {
        self.key(key.session) == Some(key)
    }
    pub fn link_comments(
        &self,
        key: Key,
        records: &mut [crate::document_reader::AnnotationRecord],
    ) {
        use paperflow_edit::replies::{Index, Relation};
        let Some(entry) = self.entries.get(&key.session).filter(|e| e.key == key) else {
            return;
        };
        if records.is_empty() {
            return;
        }
        let Some(index) = entry
            .replies
            .get_or_init(|| Index::read(&self.view_bytes(key)?))
        else {
            return;
        };
        // A page is scanned in one chunk. A truncated page must never
        // advertise navigation to a record omitted by the reader's limits.
        for i in 0..records.len() {
            let r = &records[i];
            let relation = index.relation(r.page, r.source_count, r.source_index);
            records[i].relation = match relation {
                Relation::Reply(slot)
                    if records
                        .binary_search_by_key(&(r.page, slot), |row| (row.page, row.source_index))
                        .is_err() =>
                {
                    Relation::Linked
                }
                _ => relation,
            };
        }
    }
    pub fn view_bytes(&self, key: Key) -> Option<Arc<[u8]>> {
        let entry = self.entries.get(&key.session).filter(|e| e.key == key)?;
        if entry.bound {
            self.edit.as_ref()?.snapshot(key, None).ok()
        } else {
            entry.backing.clone()
        }
    }
    fn external_bytes(&self) -> usize {
        self.entries
            .values()
            .filter_map(|entry| entry.backing.as_ref())
            .map(|bytes| bytes.len())
            .sum()
    }
    pub fn snapshot_bytes(&self) -> usize {
        self.external_bytes()
            + self
                .edit
                .as_ref()
                .map_or(0, session::Engine::resident_bytes)
    }
    fn active_snapshot_bytes(&self) -> usize {
        self.external_bytes()
            + self
                .edit
                .as_ref()
                .map_or(0, session::Engine::active_snapshot_bytes)
    }
    pub fn file_bytes(&self, id: &u64) -> Option<u64> {
        let entry = self.entries.get(id)?;
        if entry.bound {
            self.edit
                .as_ref()?
                .summary(entry.key)
                .ok()
                .map(|summary| summary.bytes as u64)
        } else {
            entry.backing.as_ref().map(|bytes| bytes.len() as u64)
        }
    }
    fn edit_engine(&mut self) -> Result<&mut session::Engine<'a>> {
        self.edit
            .as_mut()
            .ok_or_else(|| Error::new("missing_pdfium"))
    }
    fn reserve(&mut self) -> Result<()> {
        let bytes = self.external_bytes();
        self.edit_engine()?.reserve_external_snapshots(bytes)
    }
    pub fn open(&mut self, ticket: OpenTicket, path: &Path) -> std::result::Result<Key, String> {
        let id = ticket.generation;
        if id == 0 || self.entries.contains_key(&id) {
            return Err("Вкладка уже открыта".into());
        }
        let mut reader = self.engine.open(path)?;
        let count = reader.page_count()?;
        if count == 0 {
            return Err("Документ не содержит страниц".into());
        }
        let path = path.canonicalize().unwrap_or_else(|_| path.to_owned());
        // Never make VIEW depend on edit eligibility or lopdf parsing. Pin only
        // size-bounded PDFs while there is space; large books retain file I/O.
        let mut backing = None;
        let mut edit_unavailable = Some("view_snapshot_unavailable");
        if reader.format() == DocumentFormat::Pdf {
            let pinned = (|| -> Result<_> {
                let metadata =
                    std::fs::metadata(&path).map_err(|e| Error::detail("view_snapshot_io", e))?;
                if metadata.len() > paperflow_edit::pdf_buffer_budget() as u64 {
                    return Err(Error::new("pdf_memory_budget"));
                }
                if self.active_snapshot_bytes() + metadata.len() as usize
                    > paperflow_edit::snapshot_budget()
                {
                    return Err(Error::new("view_snapshot_budget"));
                }
                // The shared reader checks current physical/commit headroom
                // and rejects any size change before building an Arc.
                let bytes = session::read_snapshot(&path, metadata.len()).map_err(|e| {
                    if e.code == "session_memory_or_count_limit" {
                        Error::new("view_snapshot_budget")
                    } else {
                        Error::detail("view_snapshot_io", e)
                    }
                })?;
                let pinned = self
                    .engine
                    .open_snapshot(Arc::clone(&bytes))
                    .map_err(|e| Error::detail("view_snapshot_unavailable", e))?;
                if !pinned.page_count().is_ok_and(|count| count > 0) {
                    return Err(Error::new("view_snapshot_unavailable"));
                }
                Ok((pinned, bytes))
            })();
            match pinned {
                Ok((pinned, bytes)) => {
                    reader = pinned;
                    backing = Some(bytes);
                    edit_unavailable = None;
                }
                Err(error) => edit_unavailable = Some(error.code),
            }
        }
        let key = if let Some(edit) = self.edit.as_mut() {
            edit.reserve_view_identity(id)
                .map_err(|error| error.to_string())?
        } else {
            // PDFium is unavailable for this worker's whole lifetime; DjVu still
            // needs non-reused identities independent of native initialization.
            let next = self
                .next_readonly_incarnation
                .checked_add(1)
                .ok_or("identity_exhausted")?;
            let key = Key {
                session: id,
                incarnation: self.next_readonly_incarnation,
                revision: 0,
            };
            self.next_readonly_incarnation = next;
            key
        };
        self.entries.insert(
            id,
            Entry {
                reader,
                replies: Default::default(),
                path,
                backing,
                edit_unavailable,
                key,
                bound: false,
                ticket,
            },
        );
        Ok(key)
    }
    /// Keep the reader identity, caches and outstanding edits attached to
    /// the same bytes. This runs on the PDF owner thread, before new marks.
    pub fn adopt_library_pdf(
        &mut self,
        key: Key,
        from: &Path,
        to: PathBuf,
    ) -> std::result::Result<(), String> {
        let entry = self
            .entries
            .get_mut(&key.session)
            .filter(|e| e.key == key && e.path == from && e.reader.format() == DocumentFormat::Pdf)
            .ok_or("Вкладка PDF изменилась.")?;
        if !to.canonicalize().is_ok_and(|p| p == to) {
            return Err("Копия PDF недоступна.".into());
        }
        let mismatch = "Копия в библиотеке отличается или недоступна. Для следующих цитат откройте PDF из библиотеки.";
        if entry.bound {
            self.edit
                .as_mut()
                .ok_or(mismatch)?
                .adopt_copy(key, &to)
                .map_err(|_| mismatch)?;
        } else if let Some(baseline) = &entry.backing {
            session::verify_copy(&to, baseline).map_err(|_| mismatch)?;
        } else {
            // Large PDFs can be file-backed. Release the original file handle
            // only after successfully opening and checking its replacement.
            let reader = self.engine.open(&to)?;
            if reader.format() != DocumentFormat::Pdf
                || reader.page_count()? != entry.reader.page_count()?
                || !identical_files(from, &to).unwrap_or(false)
            {
                return Err(mismatch.into());
            }
            entry.reader = reader;
        }
        entry.path = to;
        Ok(())
    }

    pub fn close(&mut self, key: Key) -> bool {
        let id = &key.session;
        if !self
            .entries
            .get(id)
            .is_some_and(|entry| entry.key.incarnation == key.incarnation)
        {
            return false;
        }
        if let Some(entry) = self.entries.remove(id) {
            let key = entry.key;
            drop(entry); // native reader/cursor before dropping its ledger anchor
            if let Some(edit) = self.edit.as_mut() {
                let _ = edit.close(key);
            }
        }
        true
    }
    pub fn abort_open(&mut self, ticket: OpenTicket) -> Option<Key> {
        let entry = self.entries.get(&ticket.generation)?;
        if entry.ticket != ticket {
            return None;
        }
        let key = entry.key;
        self.close(key).then_some(key)
    }
    fn require_key(&self, key: Key) -> Result<()> {
        let entry = self
            .entries
            .get(&key.session)
            .ok_or_else(|| Error::new("session_closed"))?;
        let current = entry.key;
        if current.incarnation != key.incarnation {
            return Err(Error::new("stale_incarnation"));
        }
        if current != key {
            return Err(Error::new("stale_revision"));
        }
        Ok(())
    }
    /// Only confirmed current bytes leave the PDF owner thread. Pending preview
    /// bytes are deliberately excluded; a source conflict does not destroy current.
    pub fn checkpoint_recovery(&self, key: Key, sink: &crate::recovery::Sink) {
        let Some(entry) = self
            .entries
            .get(&key.session)
            .filter(|e| e.key == key && e.bound)
        else {
            return;
        };
        let Some(edit) = self.edit.as_ref() else {
            return;
        };
        let Ok(summary) = edit.summary(key) else {
            sink.fail(key, "нет сведений о сеансе правки");
            return;
        };
        if !summary.dirty {
            sink.retire(key);
            return;
        }
        let Ok(bytes) = edit.snapshot(key, None) else {
            sink.fail(key, "текущая версия недоступна");
            return;
        };
        let source = entry
            .path
            .canonicalize()
            .or_else(|_| std::path::absolute(&entry.path));
        match source {
            Ok(source) => sink.capture(
                key,
                source,
                summary.original_hash,
                summary.current_hash,
                bytes,
            ),
            Err(_) => sink.fail(key, "не определён путь исходного файла"),
        }
    }
    pub fn recover_copy(
        &self,
        directory: &Path,
        token: &crate::recovery::Token,
        output: &Path,
        cancel: &AtomicBool,
    ) -> Result<session::RecoveryReceipt> {
        let p = crate::recovery::read_token(directory, token)
            .map_err(|e| Error::detail("recovery_snapshot_invalid", e))?;
        self.edit
            .as_ref()
            .ok_or_else(|| Error::new("native_unavailable"))?
            .recover_copy(&p.source, p.original, p.hash, &p.bytes, output, cancel)
    }
    fn begin(&mut self, key: Key, cancel: &AtomicBool) -> Result<session::Summary> {
        self.require_key(key)?;
        let id = key.session;
        let entry = self
            .entries
            .get(&id)
            .ok_or_else(|| Error::new("session_closed"))?;
        if entry.bound {
            return self.edit_engine()?.summary(key);
        }
        if entry.reader.format() != DocumentFormat::Pdf {
            return Err(Error::new("djvu_read_only"));
        }
        let bytes = Arc::clone(entry.backing.as_ref().ok_or_else(|| {
            Error::new(
                entry
                    .edit_unavailable
                    .unwrap_or("view_snapshot_unavailable"),
            )
        })?);
        let path = entry.path.clone();
        // Reserve all OTHER unbound VIEW snapshots: this buffer moves into the
        // ledger on success, so it must not be charged twice.
        let external = self.external_bytes() - bytes.len();
        self.edit_engine()?.reserve_external_snapshots(external)?;
        let result = self
            .edit_engine()?
            .open_reserved_snapshot(key, &path, bytes, cancel);
        if let Ok(summary) = &result {
            let entry = self
                .entries
                .get_mut(&id)
                .expect("owner-thread entry remains open");
            entry.key = summary.key;
            entry.bound = true;
            entry.backing = None;
        }
        self.reserve()?;
        result
    }
    fn commit(&mut self, candidate: Candidate, cancel: &AtomicBool) -> Result<session::Advanced> {
        self.require_key(candidate.base)?;
        let bytes = self
            .edit_engine()?
            .snapshot(candidate.base, Some(candidate))?;
        // Stage the production reader BEFORE commit. Failure/cancellation drops
        // it and leaves both the previous reader and the ledger revision intact.
        let reader = self
            .engine
            .open_snapshot(bytes)
            .map_err(|error| Error::detail("view_candidate_open", error))?;
        let count = reader
            .page_count()
            .map_err(|error| Error::detail("view_candidate_pages", error))?;
        if count == 0 {
            return Err(Error::new("view_candidate_empty"));
        }
        let event = self.edit_engine()?.commit(candidate, cancel)?;
        let entry = self
            .entries
            .get_mut(&event.after.session)
            .expect("commit retains its owner-thread entry");
        entry.reader = reader;
        entry.replies.take();
        entry.key = event.after;
        Ok(event)
    }
    fn history(
        &mut self,
        key: Key,
        direction: Direction,
        cancel: &AtomicBool,
    ) -> Result<session::Advanced> {
        self.require_key(key)?;
        if cancel.load(std::sync::atomic::Ordering::Acquire) {
            return Err(Error::new("cancelled"));
        }
        self.reserve()?;
        let engine = self.engine;
        let (event, reader) =
            self.edit_engine()?
                .history_with(key, direction, cancel, |bytes| {
                    let reader = engine
                        .open_snapshot(bytes)
                        .map_err(|e| Error::detail("view_candidate_open", e))?;
                    let count = reader
                        .page_count()
                        .map_err(|e| Error::detail("view_candidate_pages", e))?;
                    if count == 0 {
                        return Err(Error::new("view_candidate_empty"));
                    }
                    Ok(reader)
                })?;
        let entry = self
            .entries
            .get_mut(&key.session)
            .expect("history retains its owner-thread entry");
        entry.reader = reader;
        entry.replies.take();
        entry.key = event.after;
        Ok(event)
    }
    pub fn dispatch(&mut self, command: EditCommand) -> Result<EditResult> {
        match command {
            EditCommand::Begin { key, cancel } => self.begin(key, &cancel).map(EditResult::Bound),
            EditCommand::Catalog { key, page, cancel } => {
                self.require_key(key)?;
                self.edit_engine()?
                    .catalog(key, page, &cancel)
                    .map(EditResult::Catalog)
            }
            EditCommand::Paragraphs {
                key,
                page,
                correction,
                size,
                ocr,
                cancel,
            } => {
                self.require_key(key)?;
                let mut catalog = self
                    .edit_engine()?
                    .paragraphs(key, page, correction, &cancel)?;
                if correction {
                    let layout = ocr.or_else(|| {
                        self.get(&key.session)?
                            .page_text_layout(page.checked_sub(1)? as usize, &cancel)
                            .ok()
                            .flatten()
                            .map(Arc::new)
                    });
                    if let Some(layout) = layout {
                        let fragments = layout
                            .glyphs
                            .iter()
                            .filter_map(|g| {
                                let r = g.rect;
                                Some(paperflow_edit::paragraph::Fragment {
                                    bounds: [
                                        r.x * size.width,
                                        (1. - r.y - r.height) * size.height,
                                        (r.x + r.width) * size.width,
                                        (1. - r.y) * size.height,
                                    ],
                                    text: layout.text.get(g.range.clone())?.to_owned(),
                                })
                            })
                            .collect();
                        catalog.entries =
                            paperflow_edit::paragraph::corrections(key, page, fragments);
                    }
                }
                Ok(EditResult::Paragraphs(catalog))
            }
            EditCommand::ParagraphBackground { mask, size, cancel } => {
                let token = mask.token();
                self.require_key(token.key)?;
                self.edit_engine()?
                    .paragraph_background(&mask, size, &cancel)
                    .map(|frame| EditResult::ParagraphBackground(token, frame))
            }
            EditCommand::ParagraphProof { edit, size, cancel } => {
                self.require_key(edit.token.key)?;
                self.edit_engine()?
                    .paragraph_proof(&edit, size, &cancel)
                    .map(EditResult::ParagraphProof)
            }
            EditCommand::ParagraphEdit { edit, cancel } => {
                self.require_key(edit.token.key)?;
                self.reserve()?;
                self.edit_engine()?
                    .prepare_paragraph(&edit, &cancel)
                    .map(EditResult::Prepared)
            }
            EditCommand::EditableCatalog { key, page, cancel } => {
                self.require_key(key)?;
                self.edit_engine()?
                    .edit_catalog(key, page, &cancel)
                    .map(EditResult::Catalog)
            }
            EditCommand::Assess {
                token,
                expected,
                cancel,
            } => {
                self.require_key(token.key)?;
                self.edit_engine()?
                    .assess(token, &expected, &cancel)
                    .map(EditResult::Assessed)
            }
            EditCommand::FormatOptions {
                token,
                expected,
                cancel,
            } => {
                self.require_key(token.key)?;
                self.edit_engine()?
                    .format_options(token, &expected, &cancel)
                    .map(|fonts| EditResult::FontChoices { token, fonts })
            }
            EditCommand::PrepareFormatted {
                token,
                expected,
                replacement,
                style,
                cancel,
            } => {
                self.require_key(token.key)?;
                self.reserve()?;
                self.edit_engine()?
                    .prepare_formatted(token, &expected, &replacement, &style, &cancel)
                    .map(EditResult::Prepared)
            }
            EditCommand::Prepare {
                token,
                expected,
                replacement,
                cancel,
            } => {
                self.require_key(token.key)?;
                self.reserve()?;
                self.edit_engine()?
                    .prepare(token, &expected, &replacement, &cancel)
                    .map(EditResult::Prepared)
            }
            EditCommand::PrepareAnnotation { key, mark, cancel } => {
                self.require_key(key)?;
                self.reserve()?;
                self.edit_engine()?
                    .prepare_annotation(key, &mark, &cancel)
                    .map(EditResult::Prepared)
            }
            EditCommand::AnnotationAt {
                key,
                page,
                point,
                tolerance,
                cancel,
            } => {
                self.require_key(key)?;
                self.begin(key, &cancel)?;
                self.edit_engine()?
                    .annotation_at(key, page, point, tolerance, &cancel)
                    .map(EditResult::Annotation)
            }
            EditCommand::Annotation {
                key,
                page,
                index,
                cancel,
            } => {
                self.require_key(key)?;
                self.begin(key, &cancel)?;
                self.edit_engine()?
                    .annotation(key, page, index, &cancel)
                    .map(EditResult::Annotation)
            }
            EditCommand::UpdateAnnotation { change, cancel } => {
                self.require_key(change.token.key)?;
                self.reserve()?;
                self.edit_engine()?
                    .prepare_annotation_update(&change, &cancel)
                    .map(EditResult::Prepared)
            }
            EditCommand::RemoveAnnotation { token, cancel } => {
                self.require_key(token.key)?;
                self.reserve()?;
                self.edit_engine()?
                    .prepare_annotation_removal(token, &cancel)
                    .map(EditResult::Prepared)
            }
            EditCommand::Preview {
                candidate,
                page,
                size,
                cancel,
            } => {
                self.require_key(candidate.base)?;
                self.edit_engine()?
                    .render(candidate.base, Some(candidate), page, size, &cancel)
                    .map(EditResult::Preview)
            }
            EditCommand::Commit { candidate, cancel } => {
                self.commit(candidate, &cancel).map(EditResult::Committed)
            }
            EditCommand::History {
                key,
                direction,
                cancel,
            } => self
                .history(key, direction, &cancel)
                .map(EditResult::Committed),
            EditCommand::Discard { candidate } => {
                self.require_key(candidate.base)?;
                self.edit_engine()?.discard(candidate)?;
                Ok(EditResult::Discarded)
            }
            EditCommand::Summary { key } => {
                self.require_key(key)?;
                self.edit_engine()?.summary(key).map(EditResult::Summary)
            }
            EditCommand::ExportCopy {
                key,
                output,
                cancel,
            } => {
                self.require_key(key)?;
                self.edit_engine()?
                    .export_copy(key, &output, &cancel)
                    .map(EditResult::Exported)
            }
            EditCommand::Save {
                key,
                mode,
                path,
                cancel,
            } => {
                self.require_key(key)?;
                let engine = self.edit_engine()?;
                match mode {
                    SaveMode::Copy => engine.save_copy(key, &path, &cancel),
                    SaveMode::Detached => engine.save_detached_copy(key, &path, &cancel),
                    SaveMode::Library => engine.save_library(key, &path, &cancel),
                }
                .map(EditResult::Saved)
            }
            EditCommand::CurrentText { key, page } => {
                self.require_key(key)?;
                self.get(&key.session)
                    .ok_or_else(|| Error::new("session_closed"))?
                    .page_text(page)
                    .map(|text| EditResult::Text(text.unwrap_or_default()))
                    .map_err(|error| Error::detail("view_text", error))
            }
            EditCommand::Stats => Ok(EditResult::Stats {
                documents: self.len(),
                edit_sessions: self.edit.as_ref().map_or(0, session::Engine::session_count),
                snapshot_bytes: self.snapshot_bytes(),
                owner_thread: format!("{:?}", std::thread::current().id()),
                native_prepare_entries: self
                    .edit
                    .as_ref()
                    .map_or(0, |edit| edit.prepare_metrics().native_entries),
            }),
        }
    }
}
fn identical_files(from: &Path, to: &Path) -> std::io::Result<bool> {
    let mut source = File::open(from)?;
    let mut copy = File::open(to)?;
    let mut a = vec![0; 64 * 1024];
    let mut b = vec![0; a.len()];
    loop {
        let n = source.read(&mut a)?;
        if n == 0 {
            return Ok(copy.read(&mut b[..1])? == 0);
        }
        copy.read_exact(&mut b[..n])?;
        if a[..n] != b[..n] {
            return Ok(false);
        }
    }
}
