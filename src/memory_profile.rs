//! Opt-in allocation accounting. Counts requested live Rust bytes, not committed
//! heap pages, DLL mallocs, allocator metadata or GPU allocations. Never allocates
//! or logs inside GlobalAlloc; snapshots are approximate under concurrent work.
use std::{
    alloc::{GlobalAlloc, Layout, System},
    sync::atomic::{AtomicUsize, Ordering::Relaxed},
};

static LIVE_BYTES: AtomicUsize = AtomicUsize::new(0);
static PEAK_BYTES: AtomicUsize = AtomicUsize::new(0);
static LIVE_BLOCKS: AtomicUsize = AtomicUsize::new(0);
static WORKER_DOCUMENTS: AtomicUsize = AtomicUsize::new(0);
static WORKER_TEXT_BYTES: AtomicUsize = AtomicUsize::new(0);
static WORKER_JOBS: AtomicUsize = AtomicUsize::new(0);

struct TrackingAllocator;

fn added(bytes: usize) {
    let live = LIVE_BYTES.fetch_add(bytes, Relaxed) + bytes;
    PEAK_BYTES.fetch_max(live, Relaxed);
}

// SAFETY: all pointers/layouts pass through unchanged to System. Accounting uses
// non-allocating atomics, records successful allocations only and leaves realloc
// failure ownership unchanged. Zero-sized callers remain subject to GlobalAlloc's
// normal contract. No unwind, callbacks, TLS or locks are used in these methods.
unsafe impl GlobalAlloc for TrackingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // SAFETY: the caller supplies a valid allocation layout.
        let result = unsafe { System.alloc(layout) };
        if !result.is_null() {
            added(layout.size());
            LIVE_BLOCKS.fetch_add(1, Relaxed);
        }
        result
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        // SAFETY: forwarding the caller's layout preserves the zeroed contract.
        let result = unsafe { System.alloc_zeroed(layout) };
        if !result.is_null() {
            added(layout.size());
            LIVE_BLOCKS.fetch_add(1, Relaxed);
        }
        result
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        LIVE_BYTES.fetch_sub(layout.size(), Relaxed);
        LIVE_BLOCKS.fetch_sub(1, Relaxed);
        // SAFETY: pointer/layout are the unchanged pair supplied by the caller.
        unsafe { System.dealloc(pointer, layout) };
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        // SAFETY: the caller guarantees a live allocation and valid new size.
        let result = unsafe { System.realloc(pointer, layout, new_size) };
        if !result.is_null() {
            if new_size >= layout.size() {
                added(new_size - layout.size());
            } else {
                LIVE_BYTES.fetch_sub(layout.size() - new_size, Relaxed);
            }
        }
        result
    }
}

#[global_allocator]
static ALLOCATOR: TrackingAllocator = TrackingAllocator;

pub struct Snapshot {
    pub rust_live_bytes: usize,
    pub rust_peak_bytes: usize,
    pub rust_live_blocks: usize,
    pub worker_documents: usize,
    pub worker_text_bytes: usize,
    pub worker_jobs: usize,
}

pub fn snapshot() -> Snapshot {
    Snapshot {
        rust_live_bytes: LIVE_BYTES.load(Relaxed),
        rust_peak_bytes: PEAK_BYTES.load(Relaxed),
        rust_live_blocks: LIVE_BLOCKS.load(Relaxed),
        worker_documents: WORKER_DOCUMENTS.load(Relaxed),
        worker_text_bytes: WORKER_TEXT_BYTES.load(Relaxed),
        worker_jobs: WORKER_JOBS.load(Relaxed),
    }
}

// A publication is not an atomic transaction across fields. It describes the
// last worker loop boundary, not instantaneous native heap ownership.
#[allow(
    dead_code,
    reason = "Standalone native profiles have no document worker"
)]
pub fn publish_worker(documents: usize, text_bytes: usize, jobs: usize) {
    WORKER_TEXT_BYTES.store(text_bytes, Relaxed);
    WORKER_JOBS.store(jobs, Relaxed);
    WORKER_DOCUMENTS.store(documents, Relaxed);
}
