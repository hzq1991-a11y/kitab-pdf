//! Shared-output requests that fall back to CPU bytes must keep checking demand.
use kitab_core::{RenderRequest, Rendered, TilePx};
use kitab_engine_mupdf::MupdfEngine;
use kitab_ui::engine::DocEngine;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

fn fixture() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    [
        "../../../spike/kitab/tests/fixtures/pdf/01-text-outline.pdf",
        "../../../dist/fixtures/01-text-outline.pdf",
    ]
    .into_iter()
    .map(|relative| root.join(relative))
    .find(|path| path.is_file())
    .expect("01-text-outline.pdf is required")
}

#[test]
fn shared_byte_fallback_observes_demand_after_entry_and_recovers() {
    let engine = MupdfEngine::new(1);
    let (doc, _) = engine.open(&fixture(), None).unwrap();
    for tile in [
        None,
        Some(TilePx {
            x: 0,
            y: 0,
            w: 32,
            h: 32,
        }),
    ] {
        let req = RenderRequest {
            page: 0,
            scale: 0.25,
            rotation: 0,
            tile,
            generation: 0,
        };
        // Caller-side entry checks accept the request; the actual worker sees
        // withdrawn demand. This catches adapters that check only at entry,
        // regardless of how many caller-side checks they happen to perform.
        let caller = std::thread::current().id();
        let checked_on_worker = Arc::new(AtomicBool::new(false));
        let observed = Arc::clone(&checked_on_worker);
        let cancelled = engine
            .render_shared_when(
                doc,
                req,
                Arc::new(move || {
                    let on_caller = std::thread::current().id() == caller;
                    if !on_caller {
                        observed.store(true, Ordering::Release);
                    }
                    on_caller
                }),
            )
            .unwrap();
        assert!(
            cancelled.is_none(),
            "entry-only demand checks leave obsolete fallback jobs running"
        );
        assert!(checked_on_worker.load(Ordering::Acquire));

        let rendered = engine
            .render_shared_when(doc, req, Arc::new(|| true))
            .unwrap()
            .unwrap();
        let Rendered::Bytes(actual) = rendered else {
            panic!("MuPDF must return CPU bytes");
        };
        let reference = engine
            .render_when(doc, req, Arc::new(|| true))
            .unwrap()
            .unwrap();
        assert_eq!(
            (actual.width, actual.height),
            (reference.width, reference.height)
        );
        assert_eq!(actual.bgra, reference.bgra);
        if tile.is_some() {
            assert_eq!((actual.width, actual.height), (32, 32));
        }
        assert!(!engine.rendering());
    }
    engine.close(doc);
}
