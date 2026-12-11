//! Opt-in coarse decode timers for single-threaded performance probes.
//! Timings are inclusive; reset only when no decoding is in progress.
use core::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

static NANOS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static CALLS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];
static GENERIC_NANOS: [AtomicU64; 32] = [const { AtomicU64::new(0) }; 32];
static GENERIC_CALLS: [AtomicU64; 32] = [const { AtomicU64::new(0) }; 32];
static GENERIC_PIXELS: [AtomicU64; 32] = [const { AtomicU64::new(0) }; 32];

pub(crate) struct GenericTimer {
    start: Instant,
    slot: usize,
    pixels: u64,
}
impl GenericTimer {
    pub(crate) fn new(template: usize, default_at: bool, width: u32, height: u32) -> Self {
        // template × AT layout × width bucket (<=8, <=32, <=128, larger).
        let bucket = if width <= 8 {
            0
        } else if width <= 32 {
            1
        } else if width <= 128 {
            2
        } else {
            3
        };
        Self {
            start: Instant::now(),
            slot: template * 8 + usize::from(!default_at) * 4 + bucket,
            pixels: u64::from(width) * u64::from(height),
        }
    }
}
impl Drop for GenericTimer {
    fn drop(&mut self) {
        GENERIC_NANOS[self.slot]
            .fetch_add(self.start.elapsed().as_nanos() as u64, Ordering::Relaxed);
        GENERIC_CALLS[self.slot].fetch_add(1, Ordering::Relaxed);
        GENERIC_PIXELS[self.slot].fetch_add(self.pixels, Ordering::Relaxed);
    }
}
/// Inclusive nanoseconds, calls, and nominal pixels, grouped by template/AT/width.
pub fn generic_snapshot() -> [(u64, u64, u64); 32] {
    core::array::from_fn(|i| {
        (
            GENERIC_NANOS[i].load(Ordering::Relaxed),
            GENERIC_CALLS[i].load(Ordering::Relaxed),
            GENERIC_PIXELS[i].load(Ordering::Relaxed),
        )
    })
}

pub(crate) struct Timer {
    start: Instant,
    slot: usize,
}
impl Timer {
    pub(crate) fn new(slot: usize) -> Self {
        Self {
            start: Instant::now(),
            slot,
        }
    }
}
impl Drop for Timer {
    fn drop(&mut self) {
        NANOS[self.slot].fetch_add(self.start.elapsed().as_nanos() as u64, Ordering::Relaxed);
        CALLS[self.slot].fetch_add(1, Ordering::Relaxed);
    }
}
/// Reset all counters. No decode may be running concurrently.
pub fn reset() {
    for item in NANOS
        .iter()
        .chain(CALLS.iter())
        .chain(GENERIC_NANOS.iter())
        .chain(GENERIC_CALLS.iter())
        .chain(GENERIC_PIXELS.iter())
    {
        item.store(0, Ordering::Relaxed);
    }
}
/// Return (nanoseconds, calls) for bitmap combine, generic coding, and refinement.
pub fn snapshot() -> [(u64, u64); 3] {
    core::array::from_fn(|i| {
        (
            NANOS[i].load(Ordering::Relaxed),
            CALLS[i].load(Ordering::Relaxed),
        )
    })
}
