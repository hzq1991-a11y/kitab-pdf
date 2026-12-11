//! Process-wide diagnostic counters. Capture one synchronous request at a time;
//! unrelated rendering must be idle. Worker copies are included. Nanoseconds are
//! summed CPU durations (not wall time for parallel chunks, nor GPU DMA time).
use std::sync::{
    Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Instant;

static CAPTURE: Mutex<()> = Mutex::new(());
static ACTIVE: AtomicBool = AtomicBool::new(false);
static FULL_COUNT: AtomicU64 = AtomicU64::new(0);
static FULL_BYTES: AtomicU64 = AtomicU64::new(0);
static FULL_NS: AtomicU64 = AtomicU64::new(0);
static CROP_COUNT: AtomicU64 = AtomicU64::new(0);
static CROP_BYTES: AtomicU64 = AtomicU64::new(0);
static CROP_NS: AtomicU64 = AtomicU64::new(0);
static CROP_WHOLE: AtomicU64 = AtomicU64::new(0);
static REJECTS: AtomicU64 = AtomicU64::new(0);
static REUSED_COUNT: AtomicU64 = AtomicU64::new(0);
static REUSED_BYTES: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Default)]
pub struct CopyStats {
    pub full_count: u64,
    pub full_bytes: u64,
    pub full_ns: u64,
    pub crop_count: u64,
    pub crop_bytes: u64,
    pub crop_ns: u64,
    pub crop_whole_count: u64,
    pub size_rejects: u64,
    /// Images served from a shared payload instead of being copied again.
    pub reused_count: u64,
    pub reused_bytes: u64,
}

/// Enable timing only inside `work`. `enabled=false` measures instrumentation
/// overhead in the same binary. Do not nest captures or start detached work.
pub fn capture<T>(enabled: bool, work: impl FnOnce() -> T) -> (T, CopyStats) {
    let _lock = CAPTURE.lock().unwrap_or_else(|e| e.into_inner());
    for counter in [
        &FULL_COUNT,
        &FULL_BYTES,
        &FULL_NS,
        &CROP_COUNT,
        &CROP_BYTES,
        &CROP_NS,
        &CROP_WHOLE,
        &REJECTS,
        &REUSED_COUNT,
        &REUSED_BYTES,
    ] {
        counter.store(0, Ordering::Relaxed);
    }
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            ACTIVE.store(false, Ordering::Relaxed);
        }
    }
    let reset = Reset;
    ACTIVE.store(enabled, Ordering::Relaxed);
    let result = work();
    drop(reset);
    (
        result,
        CopyStats {
            full_count: FULL_COUNT.load(Ordering::Relaxed),
            full_bytes: FULL_BYTES.load(Ordering::Relaxed),
            full_ns: FULL_NS.load(Ordering::Relaxed),
            crop_count: CROP_COUNT.load(Ordering::Relaxed),
            crop_bytes: CROP_BYTES.load(Ordering::Relaxed),
            crop_ns: CROP_NS.load(Ordering::Relaxed),
            crop_whole_count: CROP_WHOLE.load(Ordering::Relaxed),
            size_rejects: REJECTS.load(Ordering::Relaxed),
            reused_count: REUSED_COUNT.load(Ordering::Relaxed),
            reused_bytes: REUSED_BYTES.load(Ordering::Relaxed),
        },
    )
}

pub(crate) fn start() -> Option<Instant> {
    ACTIVE.load(Ordering::Relaxed).then(Instant::now)
}

pub(crate) fn copied(start: Option<Instant>, bytes: usize, crop: bool, whole: bool) {
    let Some(start) = start else { return };
    // Sample before bookkeeping so atomics are not attributed to memcpy.
    let ns = start.elapsed().as_nanos() as u64;
    let (count, size, time) = if crop {
        (&CROP_COUNT, &CROP_BYTES, &CROP_NS)
    } else {
        (&FULL_COUNT, &FULL_BYTES, &FULL_NS)
    };
    count.fetch_add(1, Ordering::Relaxed);
    size.fetch_add(bytes as u64, Ordering::Relaxed);
    time.fetch_add(ns, Ordering::Relaxed);
    if crop && whole {
        CROP_WHOLE.fetch_add(1, Ordering::Relaxed);
    }
}

pub(crate) fn rejected() {
    if ACTIVE.load(Ordering::Relaxed) {
        REJECTS.fetch_add(1, Ordering::Relaxed);
    }
}

/// An image was served from an already-copied payload: bytes that did not move.
pub(crate) fn reused(bytes: usize) {
    if ACTIVE.load(Ordering::Relaxed) {
        REUSED_COUNT.fetch_add(1, Ordering::Relaxed);
        REUSED_BYTES.fetch_add(bytes as u64, Ordering::Relaxed);
    }
}
