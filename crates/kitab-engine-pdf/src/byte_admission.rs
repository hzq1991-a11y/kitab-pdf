//! Byte admission for CPU image copies and output buffers. This bounds the
//! reservation for known draw allocations, not total RSS or interpreter scratch.
use std::sync::{Condvar, Mutex};
use std::time::Duration;
const RECHECK: Duration = Duration::from_millis(10);

pub(super) struct ByteAdmission {
    limit: usize,
    state: Mutex<State>,
    changed: Condvar,
}
#[derive(Default)]
struct State {
    bytes: usize,
    active: usize,
    peak: usize,
}
impl ByteAdmission {
    pub(super) fn new(limit: usize) -> Self {
        assert!(limit > 0);
        Self {
            limit,
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
        }
    }
    pub(super) fn acquire(&self, bytes: usize, wanted: impl Fn() -> bool) -> Option<Permit<'_>> {
        loop {
            if !wanted() {
                return None;
            }
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            // An oversized job runs alone: denying it forever would deadlock a
            // valid document, and admitting it beside another defeats the budget.
            let fits = if bytes > self.limit {
                state.active == 0
            } else {
                state
                    .bytes
                    .checked_add(bytes)
                    .is_some_and(|total| total <= self.limit)
            };
            if fits {
                state.bytes += bytes;
                state.active += 1;
                state.peak = state.peak.max(state.bytes);
                drop(state);
                let permit = Permit {
                    admission: self,
                    bytes,
                };
                return wanted().then_some(permit);
            }
            let _waited = self
                .changed
                .wait_timeout(state, RECHECK)
                .unwrap_or_else(|e| e.into_inner());
        }
    }
    pub(super) fn snapshot(&self) -> (usize, usize, usize) {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        (state.bytes, state.active, state.peak)
    }
}
pub(super) struct Permit<'a> {
    admission: &'a ByteAdmission,
    bytes: usize,
}
impl Drop for Permit<'_> {
    fn drop(&mut self) {
        let mut state = self
            .admission
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        state.bytes -= self.bytes;
        state.active -= 1;
        drop(state);
        self.admission.changed.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Instant;
    fn until(f: impl Fn() -> bool) {
        let start = Instant::now();
        while !f() {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::yield_now();
        }
    }
    #[test]
    fn budget_blocks_and_cancellation_releases_without_starting_work() {
        let budget = ByteAdmission::new(100);
        let held = budget.acquire(70, || true).unwrap();
        let live = AtomicBool::new(true);
        let entered = AtomicBool::new(false);
        std::thread::scope(|s| {
            let waiter = s.spawn(|| {
                budget
                    .acquire(40, || {
                        entered.store(true, Ordering::Release);
                        live.load(Ordering::Acquire)
                    })
                    .is_some()
            });
            until(|| entered.load(Ordering::Acquire));
            assert_eq!(budget.snapshot(), (70, 1, 70));
            live.store(false, Ordering::Release);
            assert!(!waiter.join().unwrap());
        });
        drop(held);
        assert_eq!(budget.snapshot(), (0, 0, 70));
    }
    #[test]
    fn oversized_job_runs_exclusively_and_unwind_releases_it() {
        let budget = ByteAdmission::new(100);
        let held = budget.acquire(150, || true).unwrap();
        let entered = AtomicBool::new(false);
        let live = AtomicBool::new(true);
        std::thread::scope(|s| {
            let waiter = s.spawn(|| {
                budget
                    .acquire(1, || {
                        entered.store(true, Ordering::Release);
                        live.load(Ordering::Acquire)
                    })
                    .is_some()
            });
            until(|| entered.load(Ordering::Acquire));
            assert_eq!(budget.snapshot(), (150, 1, 150));
            live.store(false, Ordering::Release);
            assert!(!waiter.join().unwrap());
        });
        drop(held);
        let _ = std::panic::catch_unwind(|| {
            let _p = budget.acquire(200, || true).unwrap();
            panic!("release probe");
        });
        assert_eq!(budget.snapshot(), (0, 0, 200));
    }
    #[test]
    fn post_acquire_cancel_returns_reservation() {
        let budget = ByteAdmission::new(100);
        let calls = AtomicUsize::new(0);
        assert!(
            budget
                .acquire(30, || calls.fetch_add(1, Ordering::Relaxed) == 0)
                .is_none()
        );
        assert_eq!(budget.snapshot(), (0, 0, 30));
    }
}
