//! Default-off preparation telemetry. These gauges count stage-owned output
//! image bytes, not retained cache Arcs, allocator overhead or decoder scratch.
//! Area scratch is a conservative source-sized allocation estimate, not RSS.
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Default)]
pub(super) struct WorkMemory {
    active: AtomicU64,
    peak_active: AtomicU64,
    tasks: AtomicU64,
    output_bytes: AtomicU64,
    peak_output_bytes: AtomicU64,
    area_estimate_bytes: AtomicU64,
    peak_area_estimate_bytes: AtomicU64,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Snapshot {
    pub active: u64,
    pub peak_active: u64,
    pub tasks: u64,
    pub output_bytes: u64,
    pub peak_output_bytes: u64,
    pub area_estimate_bytes: u64,
    pub peak_area_estimate_bytes: u64,
}

impl WorkMemory {
    pub(super) fn start(&self, enabled: bool, area_estimate: usize) -> Work<'_> {
        if !enabled {
            return Work {
                memory: None,
                output: 0,
                estimate: 0,
            };
        }
        let active = self.active.fetch_add(1, Ordering::Relaxed) + 1;
        self.peak_active.fetch_max(active, Ordering::Relaxed);
        self.tasks.fetch_add(1, Ordering::Relaxed);
        let estimate = area_estimate as u64;
        let current = self
            .area_estimate_bytes
            .fetch_add(estimate, Ordering::Relaxed)
            + estimate;
        self.peak_area_estimate_bytes
            .fetch_max(current, Ordering::Relaxed);
        Work {
            memory: Some(self),
            output: 0,
            estimate,
        }
    }

    pub(super) fn snapshot(&self) -> Snapshot {
        Snapshot {
            active: self.active.load(Ordering::Relaxed),
            peak_active: self.peak_active.load(Ordering::Relaxed),
            tasks: self.tasks.load(Ordering::Relaxed),
            output_bytes: self.output_bytes.load(Ordering::Relaxed),
            peak_output_bytes: self.peak_output_bytes.load(Ordering::Relaxed),
            area_estimate_bytes: self.area_estimate_bytes.load(Ordering::Relaxed),
            peak_area_estimate_bytes: self.peak_area_estimate_bytes.load(Ordering::Relaxed),
        }
    }
}

pub(super) struct Work<'a> {
    memory: Option<&'a WorkMemory>,
    output: u64,
    estimate: u64,
}
impl Work<'_> {
    /// Call once after successful allocation, while the result is still local.
    pub(super) fn output(&mut self, bytes: usize) {
        let Some(memory) = self.memory else { return };
        debug_assert_eq!(self.output, 0);
        self.output = bytes as u64;
        let current = memory
            .output_bytes
            .fetch_add(self.output, Ordering::Relaxed)
            + self.output;
        memory
            .peak_output_bytes
            .fetch_max(current, Ordering::Relaxed);
    }
}
impl Drop for Work<'_> {
    fn drop(&mut self) {
        let Some(memory) = self.memory else { return };
        memory
            .output_bytes
            .fetch_sub(self.output, Ordering::Relaxed);
        memory
            .area_estimate_bytes
            .fetch_sub(self.estimate, Ordering::Relaxed);
        memory.active.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn gauges_balance_on_normal_cancel_and_unwind_and_disabled_is_empty() {
        let memory = WorkMemory::default();
        let mut disabled = memory.start(false, 1000);
        disabled.output(2000);
        assert_eq!(memory.snapshot().tasks, 0);
        {
            let mut first = memory.start(true, 100);
            let mut second = memory.start(true, 200);
            first.output(10);
            second.output(20);
            let s = memory.snapshot();
            assert_eq!((s.active, s.peak_active, s.tasks), (2, 2, 2));
            assert_eq!((s.output_bytes, s.peak_output_bytes), (30, 30));
            assert_eq!(
                (s.area_estimate_bytes, s.peak_area_estimate_bytes),
                (300, 300)
            );
        }
        let _ = std::panic::catch_unwind(|| {
            let _cancelled = memory.start(true, 50);
            panic!("cancel/unwind probe");
        });
        let s = memory.snapshot();
        assert_eq!((s.active, s.output_bytes, s.area_estimate_bytes), (0, 0, 0));
        assert_eq!(s.tasks, 3);
    }
}
