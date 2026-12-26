//! Revision sessions are implemented here, independently of Slint.
use crate::{Error, Result, checkpoint, digest, native, pdf, require, save};
use pdfium_render::prelude::Pdfium;
use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    fs::{File, OpenOptions},
    io::{Read, Write},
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
pub const HISTORY_STEPS: usize = 32;
/// Extra retained historical bytes, excluding shared original/current/pending.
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
struct HistoryEntry {
    bytes: Arc<[u8]>,
    hash: [u8; 32],
    page: u32,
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
    original: Arc<[u8]>,
    current: Arc<[u8]>,
    original_hash: [u8; 32],
    current_hash: [u8; 32],
    saved_hash: [u8; 32],
    // Monotonic, at most 32 entries: even an evicted history step may have
    // changed a page still present in current. Undo never removes this proof set.
    edited_pages: BTreeSet<u32>,
    targeted_pages: BTreeSet<u32>,
    pending: Option<Pending>,
    conflicted: bool,
    undo: VecDeque<HistoryEntry>,
    redo: VecDeque<HistoryEntry>,
    truncated: bool,
}
impl Session {
    fn history_bytes(&self) -> usize {
        let mut unique: Vec<&Arc<[u8]>> = Vec::new();
        for bytes in self.undo.iter().chain(&self.redo).map(|h| &h.bytes) {
            if Arc::ptr_eq(bytes, &self.original)
                || Arc::ptr_eq(bytes, &self.current)
                || self
                    .pending
                    .as_ref()
                    .is_some_and(|p| Arc::ptr_eq(bytes, &p.bytes))
                || unique.iter().any(|old| Arc::ptr_eq(old, bytes))
            {
                continue;
            }
            unique.push(bytes);
        }
        unique.iter().map(|b| b.len()).sum()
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
    fn insert(&mut self, id: u64, path: PathBuf, source: Arc<[u8]>) -> Result<Summary> {
        require(
            self.sessions.len() < 4 && self.active_resident() + source.len() <= self.budget,
            "session_memory_or_count_limit",
        )?;
        let key = self.reserve_identity(id)?;
        self.insert_reserved(key, path, source)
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
        require(
            self.sessions.len() < 4 && self.active_resident() + source.len() <= self.budget,
            "session_memory_or_count_limit",
        )?;
        let hash = digest(&source);
        let s = Session {
            key,
            path,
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
    fn check_source(&mut self, key: Key, cancel: &AtomicBool) -> Result<()> {
        checkpoint(cancel)?;
        let s = self.session_mut(key)?;
        require(!s.conflicted, "source_changed")?;
        let same = read_source(&s.path).is_ok_and(|bytes| bytes.as_slice() == s.original.as_ref());
        if !same {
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
            bytes.len() <= crate::pdf_buffer_budget()
                && self.active_resident() + bytes.len() <= self.budget,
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
        self.pending(ticket)?;
        self.check_source(ticket.base, cancel)?;
        let revision = ticket
            .base
            .revision
            .checked_add(1)
            .ok_or_else(|| Error::new("identity_exhausted"))?;
        checkpoint(cancel)?;
        let s = self.session_mut(ticket.base)?;
        let pending = s
            .pending
            .take()
            .ok_or_else(|| Error::new("candidate_not_pending"))?;
        // The serialized, validated candidate becomes current at this point.
        s.undo.push_back(HistoryEntry {
            bytes: Arc::clone(&s.current),
            hash: s.current_hash,
            page: pending.page,
        });
        s.redo.clear();
        s.edited_pages.insert(pending.page);
        if pending.targeted {
            s.targeted_pages.insert(pending.page);
        }
        s.current_hash = digest(&pending.bytes);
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
        checkpoint(cancel)?;
        self.history_target(key, direction)?;
        self.check_source(key, cancel)?;
        // Moving an old snapshot to current can change which bytes count as
        // active. Refuse before touching either stack if the memory reservation
        // would be exceeded; a staged reader is then simply dropped.
        let target = &self.history_target(key, direction)?.bytes;
        require(
            self.active_with(Some((key.session, target))) <= self.budget,
            "session_memory_or_count_limit",
        )?;
        checkpoint(cancel)?;
        let s = self.session_mut(key)?;
        let target = match direction {
            Direction::Undo => s.undo.pop_back(),
            Direction::Redo => s.redo.pop_back(),
        }
        .expect("checked history target");
        let previous = HistoryEntry {
            bytes: Arc::clone(&s.current),
            hash: s.current_hash,
            page: target.page,
        };
        match direction {
            Direction::Undo => s.redo.push_back(previous),
            Direction::Redo => s.undo.push_back(previous),
        };
        s.current = target.bytes;
        s.current_hash = target.hash;
        s.key.revision += 1;
        s.trim_history(direction == Direction::Undo);
        Ok(Advanced {
            before: key,
            after: s.key,
            changed_page: target.page,
            invalidate_all_document_caches: true,
        })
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
}
fn read_source(path: &Path) -> Result<Vec<u8>> {
    let file = File::open(path).map_err(|e| Error::detail("source_io_error", e))?;
    let mut bytes = Vec::new();
    file.take(crate::pdf_buffer_budget() as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| Error::detail("source_io_error", e))?;
    require(
        bytes.len() <= crate::pdf_buffer_budget(),
        "pdf_memory_budget",
    )?;
    Ok(bytes)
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
        let bytes = Arc::from(read_source(path)?);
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
        let path = path
            .canonicalize()
            .map_err(|e| Error::detail("source_io_error", e))?;
        require(
            bytes.len() <= crate::pdf_buffer_budget(),
            "pdf_memory_budget",
        )?;
        let doc = pdf::load(&bytes)?;
        pdf::pages(&doc)?;
        checkpoint(cancel)?;
        drop(doc);
        require(
            read_source(&path)?.as_slice() == bytes.as_ref(),
            "source_changed",
        )?;
        self.ledger.insert(session, path, bytes)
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
        require(
            bytes.len() <= crate::pdf_buffer_budget(),
            "pdf_memory_budget",
        )?;
        let path = path
            .canonicalize()
            .map_err(|e| Error::detail("source_io_error", e))?;
        let doc = pdf::load(&bytes)?;
        pdf::pages(&doc)?;
        drop(doc);
        checkpoint(cancel)?;
        require(
            read_source(&path)?.as_slice() == bytes.as_ref(),
            "source_changed",
        )?;
        self.ledger.insert_reserved(key, path, bytes)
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
        Ok(Arc::clone(
            &self.ledger.history_target(key, direction)?.bytes,
        ))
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
    /// Transactional product save. Never overwrites an existing destination,
    /// including the original. Source conflict allows recovery of CURRENT to a
    /// distinct new file, but remains sticky and continues to block mutations.
    pub fn save_copy(
        &mut self,
        key: Key,
        output: &Path,
        cancel: &AtomicBool,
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
            native::validate_copy(
                self.pdfium,
                &s.current,
                written,
                &s.edited_pages,
                &s.targeted_pages,
                cancel,
            )
            .map_err(|error| Error::detail("save_validation_failed", error))
        })?;
        // The owner thread cannot advance/close this session during the call.
        // No fallible action belongs between publication and the saved baseline.
        s.saved_hash = s.current_hash;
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
        let source_changed =
            !read_source(&source).is_ok_and(|original| digest(&original) == original_hash);
        let published = save::copy(&source, output, bytes, cancel, |written| {
            native::validate_copy(
                self.pdfium,
                bytes,
                written,
                &BTreeSet::new(),
                &BTreeSet::new(),
                cancel,
            )
            .map_err(|e| Error::detail("save_validation_failed", e))
        })?;
        Ok(RecoveryReceipt {
            output: published.output,
            bytes: bytes.len(),
            hash: current_hash,
            source_changed,
            temporary_left: published.temporary_left,
        })
    }
    /// Diagnostic export only: create_new, no transaction or saved baseline.
    /// Once create_new succeeds, writing is a non-cancellable publish.
    pub fn export_copy(
        &mut self,
        key: Key,
        output: &Path,
        cancel: &AtomicBool,
    ) -> Result<CopyReceipt> {
        self.owner()?;
        self.ledger.check_source(key, cancel)?;
        let s = self.ledger.session(key)?;
        checkpoint(cancel)?;
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(output)
            .map_err(|e| {
                Error::detail(
                    if e.kind() == std::io::ErrorKind::AlreadyExists {
                        "output_already_exists"
                    } else {
                        "output_io_error"
                    },
                    e,
                )
            })?;
        file.write_all(&s.current)
            .and_then(|_| file.sync_all())
            .map_err(|e| Error::detail("output_io_error", e))?;
        Ok(CopyReceipt {
            key,
            bytes: s.current.len(),
            hash: s.current_hash,
        })
    }
    pub fn close(&mut self, key: Key) -> Result<()> {
        self.owner()?;
        self.ledger.close(key)
    }
}
