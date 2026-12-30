//! Production worker: every document operation is scoped to its exact Key.
use crate::document_reader::{PageSize, RenderedPage};
use crate::document_version::{Advanced, Key, OpenTicket};
use crate::format::DocumentFormat;
use crate::render_quality::{RasterRequest, RasterViewport};
use crate::{
    document_engine, document_reader, inspector, search, text_selection, thumbnails,
    worker_documents,
};
use std::{
    cell::Cell,
    collections::VecDeque,
    panic::{AssertUnwindSafe, catch_unwind},
    path::PathBuf,
    sync::{Arc, Mutex, mpsc},
};

thread_local! {
    static OPERATION: Cell<&'static str> = const { Cell::new("application") };
}

pub fn operation() -> &'static str {
    OPERATION.try_with(Cell::get).unwrap_or("shutdown")
}

/// Only a dequeued item may be skipped. Never restart a broken receiver,
/// initialization or teardown in a loop and never replay a write.
enum InFlight {
    Idle,
    Other,
    Open(OpenTicket),
    Document(Key),
    Recover(mpsc::Sender<paperflow_edit::Result<paperflow_edit::session::RecoveryReceipt>>),
}
impl InFlight {
    fn document(key: Key, label: &'static str) -> Self {
        OPERATION.set(label);
        Self::Document(key)
    }

    fn request(request: &WorkerRequest) -> Self {
        if let Some((key, op)) = request.document() {
            return Self::document(key, op);
        }
        let (label, target) = match request {
            WorkerRequest::Open { ticket, .. } => ("open", Self::Open(*ticket)),
            WorkerRequest::Edit { command, .. } => (
                "pdf-edit",
                command.document_key().map_or(Self::Other, Self::Document),
            ),
            WorkerRequest::AdoptLibraryPdf { key, .. } => ("import", Self::Document(*key)),
            WorkerRequest::RecoverCopy { reply, .. } => ("recover", Self::Recover(reply.clone())),
            _ => ("worker-control", Self::Other),
        };
        OPERATION.set(label);
        target
    }
}

pub enum WorkerRequest {
    /// Ordered shutdown drains prior edits/checkpoints, then releases PDFium.
    Stop,
    PreserveRecoveryOnExit,
    RetryRecovery,
    RecoverCopy {
        directory: PathBuf,
        token: crate::recovery::Token,
        output: PathBuf,
        cancel: Arc<std::sync::atomic::AtomicBool>,
        reply: mpsc::Sender<paperflow_edit::Result<paperflow_edit::session::RecoveryReceipt>>,
    },
    #[allow(dead_code, reason = "Some diagnostic builds only send VIEW requests")]
    Edit {
        command: worker_documents::EditCommand,
        reply: mpsc::Sender<paperflow_edit::Result<worker_documents::EditResult>>,
    },
    Properties {
        key: Key,
        revision: u64,
        path: PathBuf,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    },
    Comments {
        key: Key,
        request: inspector::ReadRequest,
    },
    Outline {
        key: Key,
        revision: u64,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    },
    WakeThumbnail,
    OcrRaster {
        key: Key,
        index: usize,
        size: document_reader::RenderSize,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
        reply: mpsc::Sender<Result<Option<RenderedPage>, String>>,
    },
    SelectionLayout {
        key: Key,
        index: usize,
        ticket: u64,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    },
    CopySelection {
        key: Key,
        job: text_selection::CopyJob,
    },
    Open {
        path: PathBuf,
        ticket: OpenTicket,
    },
    AdoptLibraryPdf {
        key: Key,
        from: PathBuf,
        to: PathBuf,
        reply: mpsc::Sender<Result<(), String>>,
    },
    Close {
        key: Key,
    },
    AbortOpen {
        ticket: OpenTicket,
    },
    Render {
        smooth_scan: bool,
        key: Key,
        index: usize,
        request: RasterRequest,
    },
    Search {
        ocr: document_reader::OcrPages,
        key: Key,
        revision: u64,
        query: String,
        total: usize,
        cancelled: Arc<std::sync::atomic::AtomicBool>,
    },
}
impl WorkerRequest {
    fn document(&self) -> Option<(Key, &'static str)> {
        match self {
            Self::Properties { key, .. } => Some((*key, "properties")),
            Self::Comments { key, .. } => Some((*key, "comments")),
            Self::Outline { key, .. } => Some((*key, "outline")),
            Self::OcrRaster { key, .. } => Some((*key, "ocr")),
            Self::SelectionLayout { key, .. } => Some((*key, "layout")),
            Self::CopySelection { key, .. } => Some((*key, "copy_selection")),
            Self::Render { key, .. } => Some((*key, "render")),
            Self::Search { key, .. } => Some((*key, "search")),
            _ => None,
        }
    }
}
/// Both panes use the same decoder thread, but each has its own cancellation
/// boundary. Never authorize work from one pane by a page number in the other.
#[derive(Default)]
pub struct RenderViewport {
    pub primary: Mutex<Option<RasterViewport>>,
    pub secondary: Mutex<Option<RasterViewport>>,
}

impl RenderViewport {
    pub fn new(primary: Option<RasterViewport>) -> Self {
        Self {
            primary: Mutex::new(primary),
            secondary: Mutex::default(),
        }
    }

    fn reset_poisoned(&self) {
        // A viewport is just a rebuildable set of render targets. Never let
        // a poisoned lock from a failed render take down the next document.
        for pane in [&self.primary, &self.secondary] {
            if pane.is_poisoned()
                && let Err(mut poisoned) = pane.lock()
            {
                poisoned.get_mut().take();
                pane.clear_poison();
            }
        }
    }
}
pub fn should_render(
    viewport: &RenderViewport,
    key: Key,
    index: usize,
    request: RasterRequest,
) -> bool {
    [&viewport.primary, &viewport.secondary].iter().any(|pane| {
        pane.lock()
            .unwrap()
            .as_ref()
            .is_some_and(|view| view.accepts(key, index, request))
    })
}
pub enum WorkerResponse {
    Properties {
        key: Key,
        revision: u64,
        result: Result<document_reader::DocumentMetadata, String>,
    },
    Comments {
        key: Key,
        revision: u64,
        result: Result<inspector::Chunk, String>,
    },
    Outline {
        key: Key,
        revision: u64,
        result: Result<document_reader::DocumentOutline, String>,
    },
    Thumbnail {
        key: Key,
        ticket: thumbnails::Ticket,
        result: Result<RenderedPage, String>,
    },
    SelectionLayout {
        key: Key,
        index: usize,
        ticket: u64,
        result: Result<Option<document_reader::PageTextLayout>, String>,
        links: Vec<document_reader::PageLink>,
    },
    Copied {
        key: Key,
        revision: u64,
        result: Result<String, String>,
    },
    Search {
        key: Key,
        update: search::SearchUpdate,
    },
    Skipped {
        key: Key,
        index: usize,
        request: RasterRequest,
    },
    Opened {
        key: Key,
        ticket: OpenTicket,
        format: DocumentFormat,
        sizes: Vec<Option<PageSize>>,
    },
    OpenFailed {
        ticket: OpenTicket,
        message: String,
    },
    DocumentFailed {
        key: Key,
    },
    Committed {
        event: Advanced,
        sizes: Vec<Option<PageSize>>,
    },
    Rendered {
        key: Key,
        index: usize,
        request: RasterRequest,
        page: RenderedPage,
    },
    RenderFailed {
        key: Key,
        index: usize,
        request: RasterRequest,
        message: String,
    },
    Stale {
        key: Key,
        operation: &'static str,
    },
}
impl WorkerResponse {
    pub fn key(&self) -> Option<Key> {
        match self {
            Self::DocumentFailed { key }
            | Self::Properties { key, .. }
            | Self::Comments { key, .. }
            | Self::Outline { key, .. }
            | Self::Thumbnail { key, .. }
            | Self::SelectionLayout { key, .. }
            | Self::Copied { key, .. }
            | Self::Search { key, .. }
            | Self::Skipped { key, .. }
            | Self::Opened { key, .. }
            | Self::Rendered { key, .. }
            | Self::RenderFailed { key, .. }
            | Self::Stale { key, .. } => Some(*key),
            Self::Committed { event, .. } => Some(event.after),
            Self::OpenFailed { .. } => None,
        }
    }
    pub fn generation(&self) -> u64 {
        match self {
            Self::OpenFailed { ticket, .. } => ticket.generation,
            _ => self.key().expect("document response has key").session,
        }
    }
}
fn clear_work(
    key: Key,
    jobs: &mut VecDeque<(Key, search::SearchJob)>,
    copies: &mut VecDeque<(Key, text_selection::CopyJob)>,
    cache: &mut search::TextCache,
    thumbnails: &thumbnails::Mailbox,
) {
    jobs.retain(|(doc, _)| *doc != key);
    copies.retain(|(doc, _)| *doc != key);
    cache.remove_document(key.session);
    thumbnails.cancel_document(key);
}
pub fn spawn(
    worker_rx: mpsc::Receiver<WorkerRequest>,
    result_tx: mpsc::SyncSender<WorkerResponse>,
    newest_visible: Arc<RenderViewport>,
    thumbnail_jobs: Arc<thumbnails::Mailbox>,
) -> std::thread::JoinHandle<()> {
    spawn_with_recovery(worker_rx, result_tx, newest_visible, thumbnail_jobs, None)
}
pub fn spawn_with_recovery(
    worker_rx: mpsc::Receiver<WorkerRequest>,
    result_tx: mpsc::SyncSender<WorkerResponse>,
    newest_visible: Arc<RenderViewport>,
    thumbnail_jobs: Arc<thumbnails::Mailbox>,
    recovery: Option<crate::recovery::Sink>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        let engine = document_engine::DocumentEngine::new();
        let mut documents = worker_documents::Documents::new(&engine);
        let mut jobs: VecDeque<(Key, search::SearchJob)> = VecDeque::new();
        let mut copies: VecDeque<(Key, text_selection::CopyJob)> = VecDeque::new();
        let mut cache = search::TextCache::new(search::TEXT_CACHE_BYTES);
        let mut copy_turn = true;
        let mut preserve_recovery = false;
        loop {
            let mut in_flight = InFlight::Idle;
            let stopped = catch_unwind(AssertUnwindSafe(|| {
                loop {
                    in_flight = InFlight::Idle;
                    OPERATION.set("worker");
                    let message = if jobs.is_empty()
                        && copies.is_empty()
                        && !thumbnail_jobs.has_work()
                    {
                        match worker_rx.recv() {
                            Ok(value) => value,
                            Err(_) => break,
                        }
                    } else {
                        match worker_rx.try_recv() {
                            Ok(value) => value,
                            Err(mpsc::TryRecvError::Disconnected) => break,
                            Err(mpsc::TryRecvError::Empty) => {
                                if let Some(work) = thumbnail_jobs.take() {
                                    in_flight = InFlight::document(work.key, "thumbnail");
                                    if documents.accepts(work.key)
                                        && let Some(reader) = documents.get(&work.key.session)
                                    {
                                        let result = reader.render_view(
                                            work.ticket.page,
                                            work.ticket.size,
                                            documents
                                                .view_bytes(work.key)
                                                .as_deref()
                                                .zip(engine.pdfium().ok()),
                                        );
                                        if !work.is_cancelled()
                                            && result_tx
                                                .send(WorkerResponse::Thumbnail {
                                                    key: work.key,
                                                    ticket: work.ticket,
                                                    result,
                                                })
                                                .is_err()
                                        {
                                            break;
                                        }
                                    }
                                    continue;
                                }
                                if jobs.is_empty() && copies.is_empty() {
                                    continue;
                                }
                                if !copies.is_empty() && (jobs.is_empty() || copy_turn) {
                                    copy_turn = false;
                                    let (key, mut job) = copies.pop_front().unwrap();
                                    in_flight = InFlight::document(key, "copy-selection");
                                    if documents.accepts(key)
                                        && !job.cancelled.load(std::sync::atomic::Ordering::Acquire)
                                        && let Some(reader) = documents.get(&key.session)
                                    {
                                        if let Some(result) = job.step(reader) {
                                            if result_tx
                                                .send(WorkerResponse::Copied {
                                                    key,
                                                    revision: job.revision,
                                                    result,
                                                })
                                                .is_err()
                                            {
                                                break;
                                            }
                                        } else {
                                            copies.push_back((key, job));
                                        }
                                    }
                                    continue;
                                }
                                copy_turn = true;
                                if let Some((key, mut job)) = jobs.pop_front() {
                                    in_flight = InFlight::document(key, "search");
                                    if documents.accepts(key)
                                        && let Some(reader) = documents.get(&key.session)
                                        && let Some(update) =
                                            job.step(key.session, reader, &mut cache)
                                    {
                                        let done = update.done;
                                        if result_tx
                                            .send(WorkerResponse::Search { key, update })
                                            .is_err()
                                        {
                                            break;
                                        }
                                        if !done && !job.is_cancelled() {
                                            jobs.push_back((key, job));
                                        }
                                    }
                                }
                                continue;
                            }
                        }
                    };
                    if let Some((key, operation)) = message.document()
                        && !documents.accepts(key)
                    {
                        let _ = result_tx.send(WorkerResponse::Stale { key, operation });
                        continue;
                    }
                    in_flight = InFlight::request(&message);
                    match message {
                        WorkerRequest::Stop => break,
                        WorkerRequest::PreserveRecoveryOnExit => {
                            preserve_recovery = true;
                        }
                        WorkerRequest::RetryRecovery => {
                            if let Some(sink) = &recovery {
                                sink.refresh();
                                for key in documents.keys() {
                                    documents.checkpoint_recovery(key, sink);
                                }
                            }
                        }
                        WorkerRequest::RecoverCopy {
                            directory,
                            token,
                            output,
                            cancel,
                            reply,
                        } => {
                            let result =
                                documents.recover_copy(&directory, &token, &output, &cancel);
                            if result.is_ok()
                                && let Some(sink) = &recovery
                            {
                                sink.clear(token);
                            }
                            let _ = reply.send(result);
                        }
                        WorkerRequest::Edit { command, reply } => {
                            let result = documents.dispatch(command);
                            if let Some(sink) = &recovery {
                                match &result {
                                    Ok(worker_documents::EditResult::Committed(event)) => {
                                        documents.checkpoint_recovery(event.after, sink)
                                    }
                                    Ok(worker_documents::EditResult::Saved(receipt)) => {
                                        documents.checkpoint_recovery(receipt.key, sink)
                                    }
                                    _ => {}
                                }
                            }
                            if let Ok(worker_documents::EditResult::Committed(event)) = &result {
                                clear_work(
                                    event.before,
                                    &mut jobs,
                                    &mut copies,
                                    &mut cache,
                                    &thumbnail_jobs,
                                );
                                let sizes = documents
                                    .get(&event.after.session)
                                    .expect("committed reader exists")
                                    .page_sizes();
                                // Same ordered result channel as all VIEW responses: UI
                                // invalidates before accepting any new-revision payload.
                                let _ = result_tx.send(WorkerResponse::Committed {
                                    event: *event,
                                    sizes,
                                });
                            }
                            let _ = reply.send(result);
                        }
                        WorkerRequest::AdoptLibraryPdf {
                            key,
                            from,
                            to,
                            reply,
                        } => {
                            let result = documents.adopt_library_pdf(key, &from, to);
                            if result.is_ok()
                                && let Some(sink) = &recovery
                            {
                                documents.checkpoint_recovery(key, sink);
                            }
                            let _ = reply.send(result);
                        }
                        WorkerRequest::Open { path, ticket } => match documents.open(ticket, &path)
                        {
                            Ok(key) => {
                                let reader = documents
                                    .get(&key.session)
                                    .expect("successful open retains reader");
                                let _ = result_tx.send(WorkerResponse::Opened {
                                    key,
                                    ticket,
                                    format: reader.format(),
                                    sizes: reader.page_sizes(),
                                });
                            }
                            Err(message) => {
                                let _ =
                                    result_tx.send(WorkerResponse::OpenFailed { ticket, message });
                            }
                        },
                        WorkerRequest::Close { key } => {
                            // Closing an earlier revision of this incarnation is valid;
                            // a close for an older incarnation must not clear new work.
                            let current = documents.key(key.session);
                            if documents.close(key)
                                && let Some(current) = current
                            {
                                if !preserve_recovery && let Some(sink) = &recovery {
                                    sink.retire(current);
                                }
                                clear_work(
                                    current,
                                    &mut jobs,
                                    &mut copies,
                                    &mut cache,
                                    &thumbnail_jobs,
                                );
                                document_engine::release_unused_resources();
                            }
                        }
                        WorkerRequest::AbortOpen { ticket } => {
                            if let Some(key) = documents.abort_open(ticket) {
                                clear_work(
                                    key,
                                    &mut jobs,
                                    &mut copies,
                                    &mut cache,
                                    &thumbnail_jobs,
                                );
                                document_engine::release_unused_resources();
                            }
                        }
                        WorkerRequest::Properties {
                            key,
                            revision,
                            path,
                            cancelled,
                        } => {
                            if !cancelled.load(std::sync::atomic::Ordering::Acquire)
                                && let Some(reader) = documents.get(&key.session)
                            {
                                let result = reader.metadata(&cancelled).map(|mut metadata| {
                                    metadata.file_bytes = documents
                                        .file_bytes(&key.session)
                                        .or_else(|| std::fs::metadata(path).ok().map(|m| m.len()));
                                    metadata
                                });
                                if !cancelled.load(std::sync::atomic::Ordering::Acquire) {
                                    let _ = result_tx.send(WorkerResponse::Properties {
                                        key,
                                        revision,
                                        result,
                                    });
                                }
                            }
                        }
                        WorkerRequest::Comments { key, request } => {
                            if !request.cancelled.load(std::sync::atomic::Ordering::Acquire)
                                && documents.accepts(key)
                                && let Some(reader) = documents.get(&key.session)
                            {
                                let mut result = inspector::read_chunk(reader, &request);
                                if let Ok(chunk) = &mut result {
                                    documents.link_comments(key, &mut chunk.records);
                                }
                                if !request.cancelled.load(std::sync::atomic::Ordering::Acquire) {
                                    let _ = result_tx.send(WorkerResponse::Comments {
                                        key,
                                        revision: request.revision,
                                        result,
                                    });
                                }
                            }
                        }
                        WorkerRequest::Outline {
                            key,
                            revision,
                            cancelled,
                        } => {
                            if !cancelled.load(std::sync::atomic::Ordering::Acquire)
                                && let Some(reader) = documents.get(&key.session)
                            {
                                let result = reader.outline(&cancelled);
                                if !cancelled.load(std::sync::atomic::Ordering::Acquire) {
                                    let _ = result_tx.send(WorkerResponse::Outline {
                                        key,
                                        revision,
                                        result,
                                    });
                                }
                            }
                        }
                        WorkerRequest::OcrRaster {
                            key,
                            index,
                            size,
                            cancelled,
                            reply,
                        } => {
                            if !cancelled.load(std::sync::atomic::Ordering::Acquire)
                                && let Some(reader) = documents.get(&key.session)
                            {
                                // Inspect off-screen pages here too. Never shadow a usable text layer.
                                let image = if matches!(reader.page_text_layout(index, &cancelled),
                            Ok(Some(layout)) if !layout.glyphs.is_empty() && !layout.text.trim().is_empty())
                                {
                                    Ok(None)
                                } else if cancelled.load(std::sync::atomic::Ordering::Acquire) {
                                    continue;
                                } else {
                                    size.validate()
                                        .and_then(|_| reader.render_for_ocr(index, size))
                                        .map(Some)
                                };
                                let _ = reply.send(image);
                            }
                        }
                        WorkerRequest::SelectionLayout {
                            key,
                            index,
                            ticket,
                            cancelled,
                        } => {
                            if !cancelled.load(std::sync::atomic::Ordering::Acquire)
                                && let Some(reader) = documents.get(&key.session)
                            {
                                let result = reader.page_text_layout(index, &cancelled);
                                let links = reader.page_links(index, &cancelled);
                                if !cancelled.load(std::sync::atomic::Ordering::Acquire) {
                                    let _ = result_tx.send(WorkerResponse::SelectionLayout {
                                        key,
                                        index,
                                        ticket,
                                        result,
                                        links,
                                    });
                                }
                            }
                        }
                        WorkerRequest::CopySelection { key, job } => {
                            copies.retain(|(doc, _)| *doc != key);
                            if !job.cancelled.load(std::sync::atomic::Ordering::Acquire) {
                                copies.push_back((key, job));
                            }
                        }
                        WorkerRequest::Search {
                            ocr,
                            key,
                            revision,
                            query,
                            total,
                            cancelled,
                        } => {
                            jobs.retain(|(doc, _)| *doc != key);
                            if !cancelled.load(std::sync::atomic::Ordering::Acquire) {
                                let mut job =
                                    search::SearchJob::new(revision, &query, total, cancelled);
                                job.ocr = ocr;
                                jobs.push_back((key, job));
                            }
                        }
                        WorkerRequest::Render {
                            smooth_scan,
                            key,
                            index,
                            request,
                        } => {
                            if !should_render(&newest_visible, key, index, request) {
                                let _ = result_tx.send(WorkerResponse::Skipped {
                                    key,
                                    index,
                                    request,
                                });
                                continue;
                            }
                            let Some(reader) = documents.get(&key.session) else {
                                continue;
                            };
                            let result = if smooth_scan {
                                reader.render_smoothed(index, request.size)
                            } else {
                                reader.render_view(
                                    index,
                                    request.size,
                                    documents
                                        .view_bytes(key)
                                        .as_deref()
                                        .zip(engine.pdfium().ok()),
                                )
                            };
                            if !should_render(&newest_visible, key, index, request) {
                                let _ = result_tx.send(WorkerResponse::Skipped {
                                    key,
                                    index,
                                    request,
                                });
                                continue;
                            }
                            match result {
                                Ok(page) => {
                                    let _ = result_tx.send(WorkerResponse::Rendered {
                                        key,
                                        index,
                                        request,
                                        page,
                                    });
                                }
                                Err(message) => {
                                    let _ = result_tx.send(WorkerResponse::RenderFailed {
                                        key,
                                        index,
                                        request,
                                        message,
                                    });
                                }
                            }
                        }
                        WorkerRequest::WakeThumbnail => thumbnail_jobs.wake_received(),
                    }
                }
            }));
            if stopped.is_ok() {
                break;
            }
            // Unwinding drops the current message and its one-shot replies.
            // Keep unrelated readers and queued work. The old recovery record
            // remains owned by this incarnation, never by its replacement.
            match in_flight {
                InFlight::Idle => break,
                InFlight::Other => {}
                InFlight::Recover(reply) => {
                    let _ = reply.send(Err(paperflow_edit::Error::new("recovery_check_output")));
                }
                InFlight::Open(ticket) => {
                    documents.abort_open(ticket);
                    let _ = result_tx.send(WorkerResponse::OpenFailed {
                        ticket,
                        message: "Сбой открытия файла. Другие вкладки доступны.".into(),
                    });
                }
                InFlight::Document(key) => {
                    newest_visible.reset_poisoned();
                    if documents.close(key) {
                        clear_work(key, &mut jobs, &mut copies, &mut cache, &thumbnail_jobs);
                        let _ = result_tx.send(WorkerResponse::DocumentFailed { key });
                    }
                }
            }
        }
    })
}
