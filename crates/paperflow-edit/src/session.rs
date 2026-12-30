//! Revision sessions are implemented here, independently of Slint.
mod history;
mod source;

use history::HistoryEntry;

use crate::{Error, Result, checkpoint, digest, native, pdf, require, save};
use pdfium_render::prelude::Pdfium;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::File,
    io::Read,
    marker::PhantomData,
    path::{Path, PathBuf},
    rc::Rc,
    sync::{Arc, atomic::AtomicBool},
    thread::{self, ThreadId},
};

pub use crate::native::{Object, Pixels, PrepareMetrics};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Key {
    pub session: u64,
    pub incarnation: u64,
    pub revision: u64,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ObjectToken {
    pub key: Key,
    pub page: u32,
    pub index: usize,
    pub fingerprint: [u8; 32],
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Candidate {
    pub base: Key,
    pub serial: u64,
}
#[derive(Debug)]
pub struct Entry {
    pub token: ObjectToken,
    pub object: Object,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub key: Key,
    pub original_hash: [u8; 32],
    pub current_hash: [u8; 32],
    pub dirty: bool,
    pub conflicted: bool,
    pub pending: Option<Candidate>,
    pub bytes: usize,
    pub history: HistoryInfo,
}
/// Source comparisons inside edit/preview/history operations only. The initial
/// VIEW read and the independent transactional save checks are not included.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SourceIo {
    pub checks: u64,
    pub bytes_read: u64,
    pub cache_hits: u64,
}
pub const HISTORY_STEPS: usize = 32;
/// Extra retained patch data, run tables and unshared snapshot bytes.
/// The nearest step is kept even if its snapshot alone exceeds this budget.
pub const HISTORY_BYTES: usize = 32 * 1024 * 1024;
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HistoryInfo {
    pub undo: usize,
    pub redo: usize,
    pub bytes: usize,
    pub truncated: bool,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Undo,
    Redo,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Advanced {
    pub before: Key,
    pub after: Key,
    pub changed_page: u32,
    pub invalidate_all_document_caches: bool,
}
#[derive(Debug)]
pub struct Frame {
    pub key: Key,
    pub preview: Option<Candidate>,
    pub page: u32,
    pub pixels: Pixels,
}
#[derive(Debug)]
pub struct CopyReceipt {
    pub key: Key,
    pub bytes: usize,
    pub hash: [u8; 32],
}

#[derive(Debug)]
pub struct SaveReceipt {
    pub key: Key,
    pub output: PathBuf,
    pub bytes: usize,
    pub hash: [u8; 32],
    pub source_changed: bool,
    pub temporary_left: Option<PathBuf>,
}

/// A checked detached copy of committed recovery bytes; no session/history is imported.
#[derive(Debug)]
pub struct RecoveryReceipt {
    pub output: PathBuf,
    pub bytes: usize,
    pub hash: [u8; 32],
    pub source_changed: bool,
    pub temporary_left: Option<PathBuf>,
}

/// UI-side revision filter. Does not own bytes or native handles. Existing page/
/// viewport tickets must still be checked in addition to this edit identity.
#[derive(Debug, Default)]
pub struct ViewGuard {
    current: Option<Key>,
    preview: Option<Candidate>,
}
impl ViewGuard {
    pub fn bind(&mut self, key: Key) {
        self.current = Some(key);
        self.preview = None;
    }
    pub fn close(&mut self) {
        self.current = None;
        self.preview = None;
    }
    pub fn accepts(&self, key: Key) -> bool {
        self.current == Some(key)
    }
    pub fn preview(&mut self, ticket: Candidate) -> bool {
        if !self.accepts(ticket.base) {
            return false;
        }
        self.preview = Some(ticket);
        true
    }
    pub fn discard_preview(&mut self) {
        self.preview = None;
    }
    pub fn accepts_frame(&self, frame: &Frame) -> bool {
        self.accepts(frame.key) && self.preview == frame.preview
    }
    pub fn advance(&mut self, event: Advanced) -> bool {
        if !self.accepts(event.before)
            || event.after.session != event.before.session
            || event.after.incarnation != event.before.incarnation
            || event.before.revision.checked_add(1) != Some(event.after.revision)
        {
            return false;
        }
        self.bind(event.after);
        true
    }
}

struct Pending {
    ticket: Candidate,
    page: u32,
    bytes: Arc<[u8]>,
    targeted: bool,
}
struct Session {
    key: Key,
    path: PathBuf,
    source: source::Source,
    original: Arc<[u8]>,
    current: Arc<[u8]>,
    original_hash: [u8; 32],
    current_hash: [u8; 32],
    saved_hash: [u8; 32],
    // Save validation covers every page edited in this session. These sets grow
    // with distinct pages and survive undo, branching and history eviction.
    // HISTORY_STEPS and HISTORY_BYTES apply only to the undo/redo snapshots.
    edited_pages: BTreeSet<u32>,
    targeted_pages: BTreeSet<u32>,
    pending: Option<Pending>,
    conflicted: bool,
    undo: VecDeque<HistoryEntry>,
    redo: VecDeque<HistoryEntry>,
    truncated: bool,
}
impl Session {
    fn validate_written(&self, pdfium: &Pdfium, written: &[u8], cancel: &AtomicBool) -> Result<()> {
        native::validate_copy(
            pdfium,
            (self.original_hash != self.current_hash).then_some(self.original.as_ref()),
            self.current_hash,
            written,
            &self.edited_pages,
            &self.targeted_pages,
            cancel,
        )
        .map_err(save::validation_error)
    }

    #[cfg(windows)]
    fn save_library(
        &mut self,
        root: &Path,
        cancel: &AtomicBool,
        validate: impl FnOnce(&Self, &[u8]) -> Result<()>,
    ) -> Result<SaveReceipt> {
        checkpoint(cancel)?;
        require(!self.conflicted, "source_changed")?;
        require(self.pending.is_none(), "save_pending_candidate")?;
        self.source.invalidate();
        let published = crate::publish_windows::library::update(
            root,
            &self.path,
            &self.original,
            &self.current,
            cancel,
            |written| validate(self, written),
        )
        .inspect_err(|error| {
            self.conflicted |= matches!(error.code, "source_changed" | "save_library_conflict");
        })?;
        // The committed bytes become the source anchor, even after undo/redo.
        // Do not advance the revision or discard either history branch.
        self.original = Arc::clone(&self.current);
        self.original_hash = self.current_hash;
        self.saved_hash = self.current_hash;
        // A retained full snapshot of the old source may no longer be shared.
        self.trim_history(true);
        Ok(SaveReceipt {
            key: self.key,
            output: published.output,
            bytes: self.current.len(),
            hash: self.current_hash,
            source_changed: false,
            temporary_left: published.temporary_left,
        })
    }

    fn history_bytes(&self) -> usize {
        let mut shared = Vec::new();
        self.undo
            .iter()
            .chain(&self.redo)
            .map(|h| h.retained(self, &mut shared))
            .sum()
    }
    fn trim_history(&mut self, prefer_undo: bool) {
        while self.undo.len() + self.redo.len() > HISTORY_STEPS
            || (self.history_bytes() > HISTORY_BYTES && self.undo.len() + self.redo.len() > 1)
        {
            // Drop only far ends. Retained snapshots always form a contiguous
            // reachable branch; never skip over a middle undo/redo step.
            if prefer_undo && !self.undo.is_empty() || self.redo.is_empty() {
                self.undo.pop_front();
            } else {
                self.redo.pop_front();
            }
            self.truncated = true;
        }
    }
    fn summary(&self) -> Summary {
        Summary {
            key: self.key,
            original_hash: self.original_hash,
            current_hash: self.current_hash,
            dirty: self.current_hash != self.saved_hash,
            conflicted: self.conflicted,
            pending: self.pending.as_ref().map(|p| p.ticket),
            bytes: self.current.len(),
            history: HistoryInfo {
                undo: self.undo.len(),
                redo: self.redo.len(),
                bytes: self.history_bytes(),
                truncated: self.truncated,
            },
        }
    }
}
struct Ledger {
    sessions: BTreeMap<u64, Session>,
    /// VIEW identities exist before edit eligibility is checked. A reserved
    /// key can bind later, in any order, but cannot be forged or reused.
    reserved: BTreeMap<u64, Key>,
    next_incarnation: u64,
    next_candidate: u64,
    budget: usize,
    admit_snapshot: fn(usize) -> bool,
}
impl Ledger {
    fn reserve_external(&mut self, bytes: usize) -> Result<()> {
        let budget = crate::snapshot_budget()
            .checked_sub(bytes)
            .ok_or_else(|| Error::new("session_memory_or_count_limit"))?;
        require(
            self.active_resident() <= budget,
            "session_memory_or_count_limit",
        )?;
        self.budget = budget;
        Ok(())
    }
    fn new() -> Self {
        Self {
            sessions: BTreeMap::new(),
            reserved: BTreeMap::new(),
            next_incarnation: 1,
            next_candidate: 1,
            budget: crate::snapshot_budget(),
            admit_snapshot: crate::snapshot_fits_available_memory,
        }
    }
    fn session(&self, key: Key) -> Result<&Session> {
        let s = self
            .sessions
            .get(&key.session)
            .ok_or_else(|| Error::new("session_closed"))?;
        require(s.key.incarnation == key.incarnation, "stale_incarnation")?;
        require(s.key.revision == key.revision, "stale_revision")?;
        Ok(s)
    }
    fn session_mut(&mut self, key: Key) -> Result<&mut Session> {
        self.session(key)?;
        self.sessions
            .get_mut(&key.session)
            .ok_or_else(|| Error::new("session_closed"))
    }
    fn resident(&self) -> usize {
        self.active_resident()
            + self
                .sessions
                .values()
                .map(Session::history_bytes)
                .sum::<usize>()
    }
    fn active_resident(&self) -> usize {
        self.active_with(None)
    }
    fn active_with(&self, replacement: Option<(u64, &Arc<[u8]>)>) -> usize {
        let mut unique: Vec<&Arc<[u8]>> = Vec::new();
        for (id, s) in &self.sessions {
            let current = replacement
                .filter(|(changed, _)| changed == id)
                .map_or(&s.current, |(_, bytes)| bytes);
            for bytes in [&s.original, current]
                .into_iter()
                .chain(s.pending.iter().map(|p| &p.bytes))
            {
                if !unique.iter().any(|old| Arc::ptr_eq(old, bytes)) {
                    unique.push(bytes);
                }
            }
        }
        unique.iter().map(|v| v.len()).sum()
    }
    fn check_binding_capacity(&self, bytes: usize) -> Result<()> {
        require(self.sessions.len() < 4, "edit_document_limit")?;
        require(
            self.active_resident() + bytes <= self.budget && (self.admit_snapshot)(bytes),
            "session_memory_or_count_limit",
        )
    }
    fn insert(&mut self, id: u64, path: PathBuf, source: Arc<[u8]>) -> Result<Summary> {
        self.check_binding_capacity(source.len())?;
        let key = self.reserve_identity(id)?;
        // Unlike a pre-existing VIEW reservation this identity is local to
        // this call; a changed memory estimate must not strand the slot.
        self.insert_reserved(key, path, source).inspect_err(|_| {
            self.reserved.remove(&id);
        })
    }
    fn reserve_identity(&mut self, id: u64) -> Result<Key> {
        require(
            id != 0 && !self.sessions.contains_key(&id) && !self.reserved.contains_key(&id),
            "session_id_in_use_or_invalid",
        )?;
        require(self.reserved.len() < 4096, "view_identity_limit")?;
        let next = self
            .next_incarnation
            .checked_add(1)
            .ok_or_else(|| Error::new("identity_exhausted"))?;
        let key = Key {
            session: id,
            incarnation: self.next_incarnation,
            revision: 0,
        };
        self.next_incarnation = next;
        self.reserved.insert(id, key);
        Ok(key)
    }
    fn reserved(&self, key: Key) -> Result<()> {
        require(
            self.reserved.get(&key.session) == Some(&key),
            "stale_view_identity",
        )
    }
    fn insert_reserved(&mut self, key: Key, path: PathBuf, source: Arc<[u8]>) -> Result<Summary> {
        self.reserved(key)?;
        self.check_binding_capacity(source.len())?;
        let hash = digest(&source);
        let s = Session {
            key,
            path,
            source: source::Source::default(),
            original: Arc::clone(&source),
            current: source,
            original_hash: hash,
            current_hash: hash,
            saved_hash: hash,
            edited_pages: BTreeSet::new(),
            targeted_pages: BTreeSet::new(),
            pending: None,
            conflicted: false,
            undo: VecDeque::new(),
            redo: VecDeque::new(),
            truncated: false,
        };
        let summary = s.summary();
        self.sessions.insert(key.session, s);
        self.reserved.remove(&key.session);
        Ok(summary)
    }
    fn adopt_copy(&mut self, key: Key, path: &Path) -> Result<()> {
        let s = self.session_mut(key)?;
        require(!s.conflicted, "source_changed")?;
        // The copy must match the immutable baseline, not a dirty current
        // revision. Changing this one anchor preserves candidates and history.
        verify_copy(path, &s.original)?;
        s.source.invalidate();
        s.path = path.to_owned();
        Ok(())
    }
    fn check_source(&mut self, key: Key, cancel: &AtomicBool) -> Result<()> {
        checkpoint(cancel)?;
        let s = self.session_mut(key)?;
        require(!s.conflicted, "source_changed")?;
        if let Err(e) = s.source.check(&s.path, &s.original, cancel) {
            if e.code == "cancelled" {
                return Err(e);
            }
            s.source.invalidate();
            s.conflicted = true;
            s.pending = None;
            return Err(Error::new("source_changed"));
        }
        checkpoint(cancel)
    }
    fn prepare_start(&mut self, key: Key, cancel: &AtomicBool) -> Result<Arc<[u8]>> {
        checkpoint(cancel)?;
        self.check_source(key, cancel)?;
        let s = self.session(key)?;
        require(s.pending.is_none(), "candidate_already_pending")?;
        require(
            s.key.revision < u64::MAX && self.next_candidate < u64::MAX,
            "identity_exhausted",
        )?;
        require(
            (self.admit_snapshot)(s.current.len()),
            "session_memory_or_count_limit",
        )?;
        Ok(Arc::clone(&s.current))
    }
    fn publish(
        &mut self,
        key: Key,
        page: u32,
        bytes: Vec<u8>,
        cancel: &AtomicBool,
    ) -> Result<Candidate> {
        checkpoint(cancel)?;
        self.check_source(key, cancel)?;
        require(
            self.session(key)?.pending.is_none(),
            "candidate_already_pending",
        )?;
        require(
            self.active_resident() + bytes.len() <= self.budget
                && (self.admit_snapshot)(bytes.len()),
            "session_memory_or_count_limit",
        )?;
        let next = self
            .next_candidate
            .checked_add(1)
            .ok_or_else(|| Error::new("identity_exhausted"))?;
        let ticket = Candidate {
            base: key,
            serial: self.next_candidate,
        };
        self.session_mut(key)?.pending = Some(Pending {
            ticket,
            page,
            bytes: Arc::from(bytes),
            targeted: false,
        });
        self.next_candidate = next;
        Ok(ticket)
    }
    fn pending(&self, ticket: Candidate) -> Result<&Pending> {
        let pending = self
            .session(ticket.base)?
            .pending
            .as_ref()
            .ok_or_else(|| Error::new("candidate_not_pending"))?;
        require(pending.ticket == ticket, "stale_candidate")?;
        Ok(pending)
    }
    fn commit(&mut self, ticket: Candidate, cancel: &AtomicBool) -> Result<Advanced> {
        checkpoint(cancel)?;
        let pending = self.pending(ticket)?;
        let revision = ticket
            .base
            .revision
            .checked_add(1)
            .ok_or_else(|| Error::new("identity_exhausted"))?;
        let hash = history::checked_hash(&pending.bytes, cancel)?;
        let previous = HistoryEntry::capture(
            self.session(ticket.base)?,
            &pending.bytes,
            hash,
            pending.page,
            None,
            cancel,
        )?;
        // Check the external source after potentially expensive diffing,
        // immediately before moving the validated candidate into the ledger.
        self.check_source(ticket.base, cancel)?;
        checkpoint(cancel)?;
        let s = self.session_mut(ticket.base)?;
        let pending = s
            .pending
            .take()
            .ok_or_else(|| Error::new("candidate_not_pending"))?;
        // The serialized, validated candidate becomes current at this point.
        s.undo.push_back(previous);
        s.redo.clear();
        s.edited_pages.insert(pending.page);
        if pending.targeted {
            s.targeted_pages.insert(pending.page);
        }
        s.current_hash = hash;
        s.current = pending.bytes;
        s.key.revision = revision;
        s.trim_history(true);
        Ok(Advanced {
            before: ticket.base,
            after: s.key,
            changed_page: pending.page,
            invalidate_all_document_caches: true,
        })
    }
    fn discard(&mut self, ticket: Candidate) -> Result<()> {
        self.pending(ticket)?;
        self.session_mut(ticket.base)?.pending = None;
        Ok(())
    }
    fn history_target(&self, key: Key, direction: Direction) -> Result<&HistoryEntry> {
        let s = self.session(key)?;
        require(s.pending.is_none(), "candidate_already_pending")?;
        require(key.revision < u64::MAX, "identity_exhausted")?;
        match direction {
            Direction::Undo => s.undo.back(),
            Direction::Redo => s.redo.back(),
        }
        .ok_or_else(|| {
            Error::new(match direction {
                Direction::Undo => "nothing_to_undo",
                Direction::Redo => "nothing_to_redo",
            })
        })
    }
    fn history(&mut self, key: Key, direction: Direction, cancel: &AtomicBool) -> Result<Advanced> {
        self.history_with(key, direction, cancel, |_| Ok(()))
            .map(|(event, ())| event)
    }

    fn restored(&self, key: Key, direction: Direction, cancel: &AtomicBool) -> Result<Arc<[u8]>> {
        checkpoint(cancel)?;
        let target = self.history_target(key, direction)?;
        let s = self.session(key)?;
        let fixed = self.active_with(Some((key.session, &s.original)));
        let bytes = target.restore(
            s,
            self.budget.saturating_sub(fixed),
            self.admit_snapshot,
            cancel,
        )?;
        require(
            self.active_with(Some((key.session, &bytes))) <= self.budget,
            "session_memory_or_count_limit",
        )?;
        Ok(bytes)
    }

    fn history_with<T>(
        &mut self,
        key: Key,
        direction: Direction,
        cancel: &AtomicBool,
        stage: impl FnOnce(Arc<[u8]>) -> Result<T>,
    ) -> Result<(Advanced, T)> {
        let bytes = self.restored(key, direction, cancel)?;
        let target = self.history_target(key, direction)?;
        let previous = HistoryEntry::capture(
            self.session(key)?,
            &bytes,
            target.hash,
            target.page,
            Some(target),
            cancel,
        )?;
        checkpoint(cancel)?;
        let reader = stage(Arc::clone(&bytes))?;
        self.check_source(key, cancel)?;
        checkpoint(cancel)?;
        let s = self.session_mut(key)?;
        let target = match direction {
            Direction::Undo => s.undo.pop_back(),
            Direction::Redo => s.redo.pop_back(),
        }
        .expect("checked history target");
        match direction {
            Direction::Undo => s.redo.push_back(previous),
            Direction::Redo => s.undo.push_back(previous),
        };
        s.current = bytes;
        s.current_hash = target.hash;
        s.key.revision += 1;
        s.trim_history(direction == Direction::Undo);
        Ok((
            Advanced {
                before: key,
                after: s.key,
                changed_page: target.page,
                invalidate_all_document_caches: true,
            },
            reader,
        ))
    }
    fn close(&mut self, key: Key) -> Result<()> {
        if let Some(reserved) = self.reserved.get(&key.session) {
            require(reserved.incarnation == key.incarnation, "stale_incarnation")?;
            self.reserved.remove(&key.session);
            return Ok(());
        }
        let s = self
            .sessions
            .get(&key.session)
            .ok_or_else(|| Error::new("session_closed"))?;
        require(s.key.incarnation == key.incarnation, "stale_incarnation")?;
        // Closing a tab must work even when its UI has not received a commit reply.
        self.sessions.remove(&key.session);
        Ok(())
    }
    fn export_copy(&mut self, key: Key, output: &Path, cancel: &AtomicBool) -> Result<CopyReceipt> {
        self.check_source(key, cancel)?;
        let s = self.session(key)?;
        checkpoint(cancel)?;
        save::copy(&s.path, output, &s.current, cancel, |written| {
            require(digest(written) == s.current_hash, "save_bytes_mismatch")
        })?;
        Ok(CopyReceipt {
            key,
            bytes: s.current.len(),
            hash: s.current_hash,
        })
    }
}
/// Compare an imported PDF with an immutable VIEW or EDIT baseline without
/// allocating another full PDF buffer.
pub fn verify_copy(path: &Path, baseline: &[u8]) -> Result<()> {
    let file = File::open(path).map_err(|e| Error::detail("source_io_error", e))?;
    source::compare(
        file,
        baseline,
        &AtomicBool::new(false),
        &mut SourceIo::default(),
    )
}

/// Read exactly the previously budgeted size. A growing file must not cause
/// another large allocation before the caller can reject it.
pub fn read_snapshot(path: &Path, size: u64) -> Result<Arc<[u8]>> {
    require(
        size <= crate::pdf_buffer_budget() as u64,
        "pdf_memory_budget",
    )?;
    require(
        crate::snapshot_fits_available_memory(size as usize),
        "session_memory_or_count_limit",
    )?;
    let io = |e| Error::detail("source_io_error", e);
    let mut file = File::open(path).map_err(io)?;
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(size as usize)
        .map_err(|_| Error::new("session_memory_or_count_limit"))?;
    (&mut file).take(size).read_to_end(&mut bytes).map_err(io)?;
    require(
        bytes.len() == size as usize && file.read(&mut [0]).map_err(io)? == 0,
        "source_changed",
    )?;
    Ok(Arc::from(bytes))
}

/// Worker-side owner. Construct inside the thread that owns PDFium. This type
/// cannot be sent/shared with the UI; commands and results contain owned data.
///
/// ```compile_fail
/// fn cannot_move_to_ui(engine: paperflow_edit::session::Engine<'static>) {
///     std::thread::spawn(move || drop(engine));
/// }
/// ```
pub struct Engine<'a> {
    pdfium: &'a Pdfium,
    ledger: Ledger,
    owner: ThreadId,
    metrics: PrepareMetrics,
    _thread_bound: PhantomData<Rc<()>>,
}
impl<'a> Engine<'a> {
    pub fn new(pdfium: &'a Pdfium) -> Self {
        Self {
            pdfium,
            ledger: Ledger::new(),
            owner: thread::current().id(),
            metrics: PrepareMetrics::default(),
            _thread_bound: PhantomData,
        }
    }
    fn owner(&self) -> Result<()> {
        require(self.owner == thread::current().id(), "wrong_owner_thread")
    }
    pub fn open(&mut self, session: u64, path: &Path, cancel: &AtomicBool) -> Result<Summary> {
        self.owner()?;
        checkpoint(cancel)?;
        let size = path
            .metadata()
            .map_err(|e| Error::detail("source_io_error", e))?
            .len();
        let bytes = read_snapshot(path, size)?;
        self.open_snapshot(session, path, bytes, cancel)
    }
    /// Bind an already displayed immutable VIEW snapshot, refusing a changed
    /// source rather than silently editing a fresh version read from disk.
    pub fn open_snapshot(
        &mut self,
        session: u64,
        path: &Path,
        bytes: Arc<[u8]>,
        cancel: &AtomicBool,
    ) -> Result<Summary> {
        self.owner()?;
        checkpoint(cancel)?;
        require(
            session != 0 && !self.ledger.sessions.contains_key(&session),
            "session_id_in_use_or_invalid",
        )?;
        self.bind_snapshot(session, None, path, bytes, cancel)
    }

    fn bind_snapshot(
        &mut self,
        session: u64,
        reserved: Option<Key>,
        path: &Path,
        bytes: Arc<[u8]>,
        cancel: &AtomicBool,
    ) -> Result<Summary> {
        let path = path
            .canonicalize()
            .map_err(|e| Error::detail("source_io_error", e))?;
        require(
            bytes.len() <= crate::pdf_buffer_budget(),
            "pdf_memory_budget",
        )?;
        self.ledger.check_binding_capacity(bytes.len())?;
        let doc = pdf::load(&bytes)?;
        pdf::pages(&doc)?;
        checkpoint(cancel)?;
        drop(doc);
        let mut source = source::Source::default();
        source.check(&path, &bytes, cancel)?;
        checkpoint(cancel)?;
        let summary = match reserved {
            Some(key) => self.ledger.insert_reserved(key, path, bytes)?,
            None => self.ledger.insert(session, path, bytes)?,
        };
        source.io = SourceIo::default();
        self.ledger.session_mut(summary.key)?.source = source;
        Ok(summary)
    }
    /// Account for VIEW snapshots not yet transferred to this ledger. The
    /// caller stays on the owner thread; retained bytes respect the machine budget.
    pub fn reserve_external_snapshots(&mut self, bytes: usize) -> Result<()> {
        self.owner()?;
        self.ledger.reserve_external(bytes)
    }
    /// Shared bytes for a memory-backed reader. No native handle escapes.
    pub fn snapshot(&self, key: Key, preview: Option<Candidate>) -> Result<Arc<[u8]>> {
        self.owner()?;
        if let Some(ticket) = preview {
            require(ticket.base == key, "stale_revision")?;
            Ok(Arc::clone(&self.ledger.pending(ticket)?.bytes))
        } else {
            Ok(Arc::clone(&self.ledger.session(key)?.current))
        }
    }
    pub fn summary(&self, key: Key) -> Result<Summary> {
        self.owner()?;
        Ok(self.ledger.session(key)?.summary())
    }
    /// Retarget the source guard only after verifying the library copy.
    pub fn adopt_copy(&mut self, key: Key, path: &Path) -> Result<()> {
        self.owner()?;
        self.ledger.adopt_copy(key, path)
    }
    /// Issue the same identity used by all VIEW requests, including documents
    /// that will never be editable. Close releases an unused reservation.
    pub fn reserve_view_identity(&mut self, session: u64) -> Result<Key> {
        self.owner()?;
        self.ledger.reserve_identity(session)
    }
    pub fn open_reserved_snapshot(
        &mut self,
        key: Key,
        path: &Path,
        bytes: Arc<[u8]>,
        cancel: &AtomicBool,
    ) -> Result<Summary> {
        self.owner()?;
        checkpoint(cancel)?;
        self.ledger.reserved(key)?;
        self.bind_snapshot(key.session, Some(key), path, bytes, cancel)
    }
    pub fn resident_bytes(&self) -> usize {
        self.ledger.resident()
    }
    pub fn active_snapshot_bytes(&self) -> usize {
        self.ledger.active_resident()
    }
    /// Stage a reader from this exact retained target before accepting history.
    pub fn history_snapshot(&self, key: Key, direction: Direction) -> Result<Arc<[u8]>> {
        self.owner()?;
        self.ledger
            .restored(key, direction, &AtomicBool::new(false))
    }
    /// Validate the reader against the very same immutable buffer that will
    /// become current. A failed stage leaves both stacks and revision intact.
    pub fn history_with<T>(
        &mut self,
        key: Key,
        direction: Direction,
        cancel: &AtomicBool,
        stage: impl FnOnce(Arc<[u8]>) -> Result<T>,
    ) -> Result<(Advanced, T)> {
        self.owner()?;
        self.ledger.history_with(key, direction, cancel, stage)
    }
    pub fn history(
        &mut self,
        key: Key,
        direction: Direction,
        cancel: &AtomicBool,
    ) -> Result<Advanced> {
        self.owner()?;
        self.ledger.history(key, direction, cancel)
    }
    pub fn session_count(&self) -> usize {
        self.ledger.sessions.len()
    }
    pub fn prepare_metrics(&self) -> PrepareMetrics {
        self.metrics
    }
    pub fn source_io(&self, key: Key) -> Result<SourceIo> {
        self.owner()?;
        Ok(self.ledger.session(key)?.source.io)
    }
    pub fn catalog(&self, key: Key, page: u32, cancel: &AtomicBool) -> Result<Vec<Entry>> {
        self.owner()?;
        checkpoint(cancel)?;
        let source = &self.ledger.session(key)?.current;
        native::catalog(self.pdfium, source, page, cancel).map(|objects| {
            objects
                .into_iter()
                .map(|object| Entry {
                    token: ObjectToken {
                        key,
                        page,
                        index: object.index,
                        fingerprint: object.fingerprint(),
                    },
                    object,
                })
                .collect()
        })
    }
    /// Picker catalog with the same page-coordinate policy as prepare. This
    /// does not qualify every font/object; prepare still performs the full audit.
    pub fn edit_catalog(&self, key: Key, page: u32, cancel: &AtomicBool) -> Result<Vec<Entry>> {
        self.owner()?;
        checkpoint(cancel)?;
        let doc = pdf::load(&self.ledger.session(key)?.current)?;
        crate::audit::edit_page(&doc, page)?;
        drop(doc);
        checkpoint(cancel)?;
        self.catalog(key, page, cancel)
    }
    /// Qualify the original object without preparing or publishing a candidate.
    /// Replacement text still requires prepare and its serialization checks.
    pub fn assess(
        &mut self,
        token: ObjectToken,
        expected: &str,
        cancel: &AtomicBool,
    ) -> Result<ObjectToken> {
        self.owner()?;
        checkpoint(cancel)?;
        let source = self.ledger.prepare_start(token.key, cancel)?;
        let request = native::Replacement {
            page: token.page,
            index: token.index,
            fingerprint: token.fingerprint,
            expected,
            replacement: expected,
        };
        match native::inspect_targeted(self.pdfium, &source, request, cancel) {
            Ok(()) => return Ok(token),
            Err(e) if e.code == "type1_profile_unavailable" => {}
            Err(e) => return Err(e),
        }
        native::inspect(
            self.pdfium,
            &source,
            native::Replacement {
                page: token.page,
                index: token.index,
                fingerprint: token.fingerprint,
                expected,
                replacement: expected,
            },
            cancel,
        )?;
        Ok(token)
    }
    pub fn prepare(
        &mut self,
        token: ObjectToken,
        expected: &str,
        replacement: &str,
        cancel: &AtomicBool,
    ) -> Result<Candidate> {
        self.owner()?;
        let source = self.ledger.prepare_start(token.key, cancel)?;
        let request = native::Replacement {
            page: token.page,
            index: token.index,
            fingerprint: token.fingerprint,
            expected,
            replacement,
        };
        let targeted = match native::replace_targeted(
            self.pdfium,
            &source,
            request,
            &crate::formatting::Style::default(),
            cancel,
            &mut self.metrics,
        ) {
            Ok(bytes) => Some(bytes),
            Err(e) if e.code == "type1_profile_unavailable" => None,
            Err(e) => return Err(e),
        };
        if let Some(bytes) = targeted {
            let candidate = self.ledger.publish(token.key, token.page, bytes, cancel)?;
            self.ledger
                .session_mut(token.key)?
                .pending
                .as_mut()
                .unwrap()
                .targeted = true;
            return Ok(candidate);
        }
        let candidate = native::replace(
            self.pdfium,
            &source,
            native::Replacement {
                page: token.page,
                index: token.index,
                fingerprint: token.fingerprint,
                expected,
                replacement,
            },
            cancel,
            &mut self.metrics,
        )?;
        self.ledger
            .publish(token.key, token.page, candidate, cancel)
    }
    /// Prepare one standard annotation. Uses the same revision, cancellation,
    /// preview, commit, Undo/Redo and SaveCopy transaction as text changes.
    pub fn paragraphs(
        &self,
        key: Key,
        page: u32,
        cover: bool,
        cancel: &AtomicBool,
    ) -> Result<crate::paragraph::Catalog> {
        self.owner()?;
        crate::paragraph::catalog(
            self.pdfium,
            &self.ledger.session(key)?.current,
            key,
            page,
            cover,
            cancel,
        )
    }
    /// Repaint the page without the live text. Never changes the ledger.
    pub fn paragraph_background(
        &self,
        mask: &crate::paragraph::Mask,
        size: (u16, u16),
        cancel: &AtomicBool,
    ) -> Result<Frame> {
        self.owner()?;
        let key = mask.token.key;
        let page = mask.token.page;
        let source = &self.ledger.session(key)?.current;
        require(
            !mask.members.is_empty(),
            "native_selection_not_unique_or_stale",
        )?;
        let pixels = native::render(
            self.pdfium,
            source,
            page,
            size.0,
            size.1,
            &mask.members,
            cancel,
        )?;
        // Some scans paint an opaque image over normal text. Editing the
        // text layer alone would leave its visible duplicate on the page.
        if mask.image_above {
            let full = native::render(self.pdfium, source, page, size.0, size.1, &[], cancel)?;
            require(full.rgba != pixels.rgba, "paragraph_occluded")?;
        }
        Ok(Frame {
            key,
            page,
            pixels,
            preview: None,
        })
    }
    /// Render a draft on the owner thread. Never publish a candidate or
    /// alter history, even if a newer keystroke cancels this request.
    pub fn paragraph_proof(
        &self,
        edit: &crate::paragraph::Edit,
        size: (u16, u16),
        cancel: &AtomicBool,
    ) -> Result<(Frame, Option<crate::paragraph::ProofLayout>)> {
        self.owner()?;
        let key = edit.token.key;
        let page = edit.token.page;
        let source = &self.ledger.session(key)?.current;
        let (bytes, layout) = crate::paragraph::prepare_layout(self.pdfium, source, edit, cancel)?;
        let pixels = native::render(self.pdfium, &bytes, page, size.0, size.1, &[], cancel)?;
        Ok((
            Frame {
                key,
                page,
                pixels,
                preview: None,
            },
            layout,
        ))
    }
    pub fn prepare_paragraph(
        &mut self,
        edit: &crate::paragraph::Edit,
        cancel: &AtomicBool,
    ) -> Result<Candidate> {
        self.owner()?;
        let key = edit.token.key;
        let source = self.ledger.prepare_start(key, cancel)?;
        let bytes = crate::paragraph::prepare(self.pdfium, &source, edit, cancel)?;
        let candidate = self.ledger.publish(key, edit.token.page, bytes, cancel)?;
        self.ledger
            .session_mut(key)?
            .pending
            .as_mut()
            .unwrap()
            .targeted = true;
        Ok(candidate)
    }
    pub fn prepare_annotation(
        &mut self,
        key: Key,
        mark: &crate::annotation::Mark,
        cancel: &AtomicBool,
    ) -> Result<Candidate> {
        self.owner()?;
        let source = self.ledger.prepare_start(key, cancel)?;
        let bytes = native::annotate(self.pdfium, &source, mark, cancel)?;
        let candidate = self.ledger.publish(key, mark.page, bytes, cancel)?;
        self.ledger
            .session_mut(key)?
            .pending
            .as_mut()
            .unwrap()
            .targeted = true;
        Ok(candidate)
    }
    pub fn annotation(
        &mut self,
        key: Key,
        page: u32,
        index: usize,
        cancel: &AtomicBool,
    ) -> Result<crate::annotation::Entry> {
        self.owner()?;
        let source = self.ledger.prepare_start(key, cancel)?;
        native::annotation_entry(self.pdfium, &source, key, page, index, cancel)
    }
    pub fn annotation_at(
        &mut self,
        key: Key,
        page: u32,
        point: [f32; 2],
        tolerance: f32,
        cancel: &AtomicBool,
    ) -> Result<crate::annotation::Entry> {
        self.owner()?;
        let source = self.ledger.prepare_start(key, cancel)?;
        let index = crate::annotation::pick(&source, page, point, tolerance, cancel)?;
        native::annotation_entry(self.pdfium, &source, key, page, index, cancel)
    }
    pub fn prepare_annotation_update(
        &mut self,
        change: &crate::annotation::Change,
        cancel: &AtomicBool,
    ) -> Result<Candidate> {
        self.owner()?;
        let key = change.token.key;
        let source = self.ledger.prepare_start(key, cancel)?;
        let bytes = native::update_annotation(self.pdfium, &source, change, cancel)?;
        let candidate = self.ledger.publish(key, change.token.page, bytes, cancel)?;
        self.ledger
            .session_mut(key)?
            .pending
            .as_mut()
            .unwrap()
            .targeted = true;
        Ok(candidate)
    }
    pub fn prepare_annotation_removal(
        &mut self,
        token: crate::annotation::Token,
        cancel: &AtomicBool,
    ) -> Result<Candidate> {
        self.owner()?;
        let source = self.ledger.prepare_start(token.key, cancel)?;
        let bytes = native::remove_annotation(self.pdfium, &source, token, cancel)?;
        let candidate = self.ledger.publish(token.key, token.page, bytes, cancel)?;
        self.ledger
            .session_mut(token.key)?
            .pending
            .as_mut()
            .unwrap()
            .targeted = true;
        Ok(candidate)
    }
    pub fn format_options(
        &mut self,
        token: ObjectToken,
        expected: &str,
        cancel: &AtomicBool,
    ) -> Result<Vec<crate::formatting::FontChoice>> {
        self.owner()?;
        let source = self.ledger.prepare_start(token.key, cancel)?;
        let request = native::Replacement {
            page: token.page,
            index: token.index,
            fingerprint: token.fingerprint,
            expected,
            replacement: expected,
        };
        match native::inspect_targeted(self.pdfium, &source, request, cancel) {
            Ok(()) => return crate::system_fonts::choices(token.key, token.page, cancel),
            Err(e) if e.code == "type1_profile_unavailable" => {}
            Err(e) => return Err(e),
        }
        native::format_options(
            self.pdfium,
            &source,
            native::Replacement {
                page: token.page,
                index: token.index,
                fingerprint: token.fingerprint,
                expected,
                replacement: expected,
            },
            token.key,
            cancel,
        )
    }
    pub fn prepare_formatted(
        &mut self,
        token: ObjectToken,
        expected: &str,
        replacement: &str,
        style: &crate::formatting::Style,
        cancel: &AtomicBool,
    ) -> Result<Candidate> {
        self.owner()?;
        crate::position::validate(style.offset)?;
        if let Some(font) = &style.font {
            require(
                font.key == token.key && font.page == token.page,
                "format_stale_font",
            )?;
        }
        let source = self.ledger.prepare_start(token.key, cancel)?;
        let request = native::Replacement {
            page: token.page,
            index: token.index,
            fingerprint: token.fingerprint,
            expected,
            replacement,
        };
        match native::replace_targeted(
            self.pdfium,
            &source,
            request,
            style,
            cancel,
            &mut self.metrics,
        ) {
            Ok(bytes) => {
                let candidate = self.ledger.publish(token.key, token.page, bytes, cancel)?;
                self.ledger
                    .session_mut(token.key)?
                    .pending
                    .as_mut()
                    .unwrap()
                    .targeted = true;
                return Ok(candidate);
            }
            Err(e) if e.code == "type1_profile_unavailable" => {}
            Err(e) => return Err(e),
        }
        let candidate = native::replace_formatted(
            self.pdfium,
            &source,
            native::Replacement {
                page: token.page,
                index: token.index,
                fingerprint: token.fingerprint,
                expected,
                replacement,
            },
            token.key,
            style,
            cancel,
            &mut self.metrics,
        )?;
        self.ledger
            .publish(token.key, token.page, candidate, cancel)
    }
    pub fn discard(&mut self, ticket: Candidate) -> Result<()> {
        self.owner()?;
        self.ledger.discard(ticket)
    }
    pub fn commit(&mut self, ticket: Candidate, cancel: &AtomicBool) -> Result<Advanced> {
        self.owner()?;
        self.ledger.commit(ticket, cancel)
    }
    pub fn render(
        &self,
        key: Key,
        preview: Option<Candidate>,
        page: u32,
        size: (u16, u16),
        cancel: &AtomicBool,
    ) -> Result<Frame> {
        self.owner()?;
        let source = if let Some(ticket) = preview {
            require(ticket.base == key, "stale_revision")?;
            &self.ledger.pending(ticket)?.bytes
        } else {
            &self.ledger.session(key)?.current
        };
        let pixels = native::render(self.pdfium, source, page, size.0, size.1, &[], cancel)?;
        Ok(Frame {
            key,
            preview,
            page,
            pixels,
        })
    }
    /// Publish this session's committed revision only to its own library PDF.
    /// A failed eligibility check never falls back to overwriting another path.
    pub fn save_library(
        &mut self,
        key: Key,
        root: &Path,
        cancel: &AtomicBool,
    ) -> Result<SaveReceipt> {
        self.owner()?;
        checkpoint(cancel)?;
        let session = self.ledger.session_mut(key)?;
        #[cfg(windows)]
        {
            session.save_library(root, cancel, |s, written| {
                s.validate_written(self.pdfium, written, cancel)
            })
        }
        #[cfg(not(windows))]
        {
            let _ = (session, root);
            Err(Error::new("save_library_unsupported"))
        }
    }

    /// Transactional product save. Never overwrites an existing destination,
    /// including the original. Source conflict allows recovery of CURRENT to a
    /// distinct new file, but remains sticky and continues to block mutations.
    pub fn save_copy(
        &mut self,
        key: Key,
        output: &Path,
        cancel: &AtomicBool,
    ) -> Result<SaveReceipt> {
        self.publish_copy(key, output, cancel, true)
    }

    /// Export a separate checked PDF without marking the library original saved.
    pub fn save_detached_copy(
        &mut self,
        key: Key,
        output: &Path,
        cancel: &AtomicBool,
    ) -> Result<SaveReceipt> {
        self.publish_copy(key, output, cancel, false)
    }

    fn publish_copy(
        &mut self,
        key: Key,
        output: &Path,
        cancel: &AtomicBool,
        mark_saved: bool,
    ) -> Result<SaveReceipt> {
        self.owner()?;
        checkpoint(cancel)?;
        let s = self.ledger.session(key)?;
        require(s.pending.is_none(), "save_pending_candidate")?;
        let guard = save::SourceGuard::open(&s.path, &s.original)?;
        let s = self.ledger.session_mut(key)?;
        s.conflicted |= guard.changed;
        let source_changed = s.conflicted;
        let published = save::copy(&s.path, output, &s.current, cancel, |written| {
            s.validate_written(self.pdfium, written, cancel)
        })?;
        // The owner thread cannot advance/close this session during the call.
        // No fallible action belongs between publication and the saved baseline.
        if mark_saved {
            s.saved_hash = s.current_hash;
        }
        Ok(SaveReceipt {
            key,
            output: published.output,
            bytes: s.current.len(),
            hash: s.current_hash,
            source_changed,
            temporary_left: published.temporary_left,
        })
    }
    /// Validate and publish detached recovery bytes to a DISTINCT absent output.
    /// The original may have changed/disappeared; it is never used as PDF content.
    pub fn recover_copy(
        &self,
        source: &Path,
        original_hash: [u8; 32],
        current_hash: [u8; 32],
        bytes: &[u8],
        output: &Path,
        cancel: &AtomicBool,
    ) -> Result<RecoveryReceipt> {
        self.owner()?;
        checkpoint(cancel)?;
        require(
            !bytes.is_empty() && bytes.len() <= crate::pdf_buffer_budget(),
            "candidate_bytes_limit",
        )?;
        require(digest(bytes) == current_hash, "recovery_hash_mismatch")?;
        let doc = pdf::load(bytes)?;
        let pages = pdf::pages(&doc)?;
        require(!pages.is_empty(), "page_count_limit")?;
        // Compare names even when the source file itself is missing.
        let source = source
            .canonicalize()
            .or_else(|_| {
                let parent = source
                    .parent()
                    .ok_or_else(|| std::io::Error::other("Missing source parent"))?;
                Ok::<_, std::io::Error>(
                    parent.canonicalize()?.join(
                        source
                            .file_name()
                            .ok_or_else(|| std::io::Error::other("Missing source name"))?,
                    ),
                )
            })
            .or_else(|_| std::path::absolute(source))
            .map_err(|e| Error::detail("save_io_error", e))?;
        let source_changed = !source::matches_digest(&source, original_hash, cancel);
        let published = save::copy(&source, output, bytes, cancel, |written| {
            native::validate_copy(
                self.pdfium,
                None,
                current_hash,
                written,
                &BTreeSet::new(),
                &BTreeSet::new(),
                cancel,
            )
            .map_err(save::validation_error)
        })?;
        Ok(RecoveryReceipt {
            output: published.output,
            bytes: bytes.len(),
            hash: current_hash,
            source_changed,
            temporary_left: published.temporary_left,
        })
    }
    /// A diagnostic export uses the same no-clobber publication as a product
    /// copy, but never changes the saved baseline.
    pub fn export_copy(
        &mut self,
        key: Key,
        output: &Path,
        cancel: &AtomicBool,
    ) -> Result<CopyReceipt> {
        self.owner()?;
        self.ledger.export_copy(key, output, cancel)
    }
    pub fn close(&mut self, key: Key) -> Result<()> {
        self.owner()?;
        self.ledger.close(key)
    }
}
