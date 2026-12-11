//! Scoped image sampling for scene preparation on the calling thread.
//!
//! Sampling is encoded into brushes before raster workers run. Callers preparing
//! scenes on other threads must explicitly carry the captured value to those threads.
use std::cell::Cell;

thread_local! {
    static NEAREST: Cell<bool> = const { Cell::new(false) };
}

/// Whether image brushes prepared on this thread use nearest-neighbor sampling.
pub fn nearest() -> bool {
    NEAREST.with(Cell::get)
}

/// Prepare/render with a sampling snapshot, restoring it even when drawing unwinds.
pub fn with_nearest<T>(nearest: bool, draw: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            NEAREST.with(|value| value.set(self.0));
        }
    }
    let _restore = Restore(NEAREST.with(|value| value.replace(nearest)));
    draw()
}

pub use crate::area::{area_scene, area_scene_shared_with_check, area_scene_with_check};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scopes_restore_after_nesting_and_unwind() {
        assert!(!nearest());
        with_nearest(true, || {
            assert!(nearest());
            with_nearest(false, || assert!(!nearest()));
            assert!(nearest());
        });
        let _ = std::panic::catch_unwind(|| with_nearest(true, || panic!("draw failed")));
        assert!(!nearest());
    }

    #[test]
    fn independent_threads_do_not_share_sampling() {
        with_nearest(true, || {
            std::thread::spawn(|| {
                assert!(!nearest());
                with_nearest(true, || assert!(nearest()));
                assert!(!nearest());
            })
            .join()
            .unwrap();
            assert!(nearest());
        });
    }
}
