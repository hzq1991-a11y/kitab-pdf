//! Rendering activity must include queue waits and must clear on every exit.

use super::*;

fn fixture() -> PathBuf {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    [
        "../../../spike/kitab-integration/tests/fixtures/pdf/01-text-outline.pdf",
        "../../../spike/kitab/tests/fixtures/pdf/01-text-outline.pdf",
        "../../../dist/fixtures/01-text-outline.pdf",
    ]
    .into_iter()
    .map(|relative| root.join(relative))
    .find(|path| path.is_file())
    .expect("01-text-outline.pdf is required for rendering activity tests")
}

fn request() -> RenderRequest {
    RenderRequest {
        page: 0,
        scale: 0.25,
        rotation: 0,
        tile: None,
        generation: 0,
    }
}

fn wait_for_count(engine: &PdfSceneEngine, count: u64) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if engine.rendering.load(Ordering::Relaxed) == count {
            return true;
        }
        std::thread::yield_now();
    }
    false
}

#[test]
fn cpu_and_shared_requests_count_lock_waits_and_finish_independently() {
    let engine = PdfSceneEngine::new();
    let (doc, _) = engine.open(&fixture(), None).expect("open fixture");
    let document = engine.doc(doc).unwrap();
    // Neither request can finish before it is observed. No GPU is required:
    // the shared request waits at the GPU lock, then takes the CPU fallback.
    let scenes = document.scenes.lock().unwrap();
    let mut gpu = engine.gpu.lock().unwrap();
    gpu.unavailable = true;
    let (both_queued, one_remaining, cpu, shared) = std::thread::scope(|scope| {
        let cpu = scope.spawn(|| engine.render(doc, request()));
        let shared = scope.spawn(|| engine.render_shared(doc, request()));
        let both_queued = wait_for_count(&engine, 2) && engine.rendering();
        drop(scenes);
        let cpu = cpu.join();
        let one_remaining = engine.rendering.load(Ordering::Relaxed) == 1 && engine.rendering();
        // Release both locks before assertions, so a failed assertion cannot
        // strand a scoped render thread and hang the test process.
        drop(gpu);
        let shared = shared.join();
        (both_queued, one_remaining, cpu, shared)
    });
    assert!(
        both_queued,
        "CPU and shared requests should both be in flight"
    );
    assert!(
        one_remaining,
        "finishing one request must not hide the other"
    );
    assert!(cpu.unwrap().unwrap().is_some());
    assert!(matches!(shared.unwrap().unwrap(), Some(Rendered::Bytes(_))));
    assert!(!engine.rendering());
    assert_eq!(engine.rendering.load(Ordering::Relaxed), 0);
    engine.close(doc);
}

#[test]
fn stale_failed_and_closed_requests_do_not_leave_rendering_busy() {
    let engine = PdfSceneEngine::new();
    let (doc, _) = engine.open(&fixture(), None).expect("open fixture");
    engine.set_generation(doc, 1);
    assert!(engine.render(doc, request()).unwrap().is_none());
    assert!(!engine.rendering());
    assert!(engine.render_shared(doc, request()).unwrap().is_none());
    assert!(!engine.rendering());
    let invalid_page = RenderRequest {
        page: u32::MAX,
        generation: 1,
        ..request()
    };
    assert!(engine.render(doc, invalid_page).is_err());
    assert!(!engine.rendering());
    assert!(engine.render_shared(doc, invalid_page).is_err());
    assert!(!engine.rendering());
    engine.close(doc);
    assert!(engine.render(doc, request()).is_err());
    assert!(!engine.rendering());
    assert!(engine.render_shared(doc, request()).is_err());
    assert!(!engine.rendering());
}

#[test]
fn unwinding_balances_the_render_counter() {
    let counter = AtomicU64::new(0);
    let result = std::panic::catch_unwind(|| {
        let _render = RenderInFlight::new(&counter);
        assert_eq!(counter.load(Ordering::Relaxed), 1);
        panic!("a render unwinds");
    });
    assert!(result.is_err());
    assert_eq!(counter.load(Ordering::Relaxed), 0);
}

#[test]
fn router_reports_pdf_activity() {
    let engine = RoutingEngine::new(
        PdfSceneEngine::new(),
        kitab_engine_mupdf::MupdfEngine::new(1),
    );
    assert!(!engine.rendering());
    let render = RenderInFlight::new(&engine.pdf.rendering);
    assert!(engine.rendering());
    drop(render);
    assert!(!engine.rendering());
}
