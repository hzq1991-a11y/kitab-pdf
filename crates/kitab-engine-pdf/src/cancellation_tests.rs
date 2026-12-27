//! Cancelled requests must leave no scene, GPU work or CPU fallback behind.

use super::*;
use std::sync::mpsc::{self, Receiver};
use std::time::Duration;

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
    .expect("01-text-outline.pdf is required for cancellation tests")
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

/// Notify entry once, without identifying a checkpoint by callback call count.
/// Capture the current value before notifying: the first check is allowed to
/// pass even when the receiving thread cancels immediately after the signal.
fn notified_wanted() -> (Wanted, Arc<AtomicBool>, Receiver<()>) {
    let enabled = Arc::new(AtomicBool::new(true));
    let flag = Arc::clone(&enabled);
    let (sender, entered) = mpsc::channel();
    let sender = Mutex::new(Some(sender));
    let wanted: Wanted = Arc::new(move || {
        let current = flag.load(Ordering::Acquire);
        if let Some(sender) = sender.lock().unwrap().take() {
            let _ = sender.send(());
        }
        current
    });
    (wanted, enabled, entered)
}

fn assert_no_work(engine: &PdfSceneEngine, document: &Doc) {
    assert!(document.scenes.lock().unwrap().pages.is_empty());
    assert!(document.tile_bounds.lock().unwrap().is_empty());
    assert_eq!(
        engine.gpu_counts(),
        (0, 0),
        "cancelled work is not a fallback"
    );
    assert_eq!(engine.gpu_cache_hits(), 0);
    let gpu = engine.gpu.lock().unwrap();
    assert!(
        gpu.renderer.is_none(),
        "cancellation must not initialize a GPU"
    );
    assert!(!gpu.warming);
    assert!(gpu.results.entries.is_empty());
    drop(gpu);
    assert!(!engine.rendering());
    assert_eq!(engine.rendering.load(Ordering::Relaxed), 0);
}

#[test]
fn false_wanted_skips_byte_render_without_compiling_or_leaving_activity() {
    let engine = PdfSceneEngine::new();
    let (doc, _) = engine.open(&fixture(), None).expect("open fixture");
    let document = engine.doc(doc).expect("retained document");
    assert!(
        engine
            .render_when(doc, request(), Arc::new(|| false))
            .unwrap()
            .is_none()
    );
    assert_no_work(&engine, &document);
    engine.close(doc);
}

#[test]
fn false_wanted_skips_shared_render_without_gpu_or_cpu_fallback() {
    let engine = PdfSceneEngine::new();
    let (doc, _) = engine.open(&fixture(), None).expect("open fixture");
    let document = engine.doc(doc).expect("retained document");
    assert!(
        engine
            .render_shared_when(doc, request(), Arc::new(|| false))
            .unwrap()
            .is_none()
    );
    assert_no_work(&engine, &document);
    engine.close(doc);
}

#[test]
fn stale_generations_cancel_and_out_of_order_updates_never_rewind() {
    let engine = PdfSceneEngine::new();
    let (doc, _) = engine.open(&fixture(), None).expect("open fixture");
    let document = engine.doc(doc).expect("retained document");
    engine.set_generation(doc, 9);
    engine.set_generation(doc, 4);
    engine.set_generation(doc, 8);
    assert_eq!(document.generation.load(Ordering::Relaxed), 9);
    let stale = RenderRequest {
        generation: 8,
        ..request()
    };
    assert!(
        engine
            .render_when(doc, stale, Arc::new(|| true))
            .unwrap()
            .is_none()
    );
    assert!(
        engine
            .render_shared_when(doc, stale, Arc::new(|| true))
            .unwrap()
            .is_none()
    );
    assert_no_work(&engine, &document);
    engine.close(doc);
}

#[test]
fn cpu_fallback_does_not_wait_for_gpu_lock_and_counts_once() {
    let engine = PdfSceneEngine::new();
    let (doc, _) = engine.open(&fixture(), None).expect("open fixture");
    let gpu = engine.gpu.lock().unwrap();
    // Quarter turns go to the CPU, so this must not wait on the held GPU mutex
    // merely to record that it fell back.
    let req = RenderRequest {
        rotation: 90,
        ..request()
    };
    let wanted: Wanted = Arc::new(|| true);
    let (sender, receiver) = mpsc::channel();
    let attempt = std::thread::scope(|scope| {
        let pending = scope.spawn(|| {
            let attempt = engine.render_on_gpu(doc, &req, &wanted);
            sender.send(()).unwrap();
            attempt
        });
        assert!(
            receiver.recv_timeout(Duration::from_secs(1)).is_ok(),
            "CPU fallback must finish while the GPU lock is held"
        );
        pending.join().unwrap()
    });
    // The point of the test is that fallback completed while this was held.
    drop(gpu);
    assert!(matches!(attempt, GpuAttempt::Fallback));
    assert_eq!(
        engine.gpu_counts(),
        (0, 1),
        "one live CPU fallback is counted once"
    );
    assert!(!engine.rendering());
    engine.close(doc);
}

#[test]
fn scene_lock_wait_rechecks_cancellation_before_compilation() {
    let engine = PdfSceneEngine::new();
    let (doc, _) = engine.open(&fixture(), None).expect("open fixture");
    let document = engine.doc(doc).expect("retained document");
    let scenes = document.scenes.lock().unwrap();
    let (wanted, enabled, entered) = notified_wanted();
    let (notified, result) = std::thread::scope(|scope| {
        // Use the scene helper directly so the one notification is its check
        // immediately before acquiring the held lock, rather than an earlier
        // render-entry check. No assumptions about callback counts are needed.
        let pending = scope.spawn(|| {
            compiled_scene_when(&document, 0, scene_detail(request().scale), wanted.as_ref())
        });
        let notified = entered.recv_timeout(Duration::from_secs(5)).is_ok();
        enabled.store(false, Ordering::Release);
        // Always release the lock before joining or asserting, including when
        // entry notification times out, so a failing test cannot strand a scope.
        drop(scenes);
        (notified, pending.join())
    });
    assert!(
        notified,
        "scene request did not enter its cancellation check"
    );
    assert!(result.unwrap().unwrap().is_none());
    assert_no_work(&engine, &document);
    engine.close(doc);
}

#[test]
fn gpu_lock_wait_cancels_without_compiling_or_starting_fallback() {
    let engine = PdfSceneEngine::new();
    let (doc, _) = engine.open(&fixture(), None).expect("open fixture");
    let document = engine.doc(doc).expect("retained document");
    let mut gpu = engine.gpu.lock().unwrap();
    gpu.unavailable = true;
    let (wanted, enabled, entered) = notified_wanted();
    let req = request();
    let (notified, result) = std::thread::scope(|scope| {
        // The document helper's first check precedes its first GPU lock. It
        // avoids environment-dependent GPU switches and never opens a device.
        let pending = scope.spawn(|| engine.render_on_gpu_document(doc, &document, &req, &wanted));
        let notified = entered.recv_timeout(Duration::from_secs(5)).is_ok();
        enabled.store(false, Ordering::Release);
        drop(gpu);
        (notified, pending.join())
    });
    assert!(notified, "GPU request did not enter its cancellation check");
    assert!(matches!(result.unwrap(), GpuAttempt::Cancelled));
    assert_no_work(&engine, &document);
    engine.close(doc);
}

#[test]
fn router_preserves_cancellation_after_initial_acceptance_for_both_paths() {
    let engine = RoutingEngine::new(
        PdfSceneEngine::new(),
        kitab_engine_mupdf::MupdfEngine::new(1),
    );
    let (doc, _) = engine.open(&fixture(), None).expect("open fixture");
    let document = engine
        .pdf
        .doc(RoutingEngine::<kitab_engine_mupdf::MupdfEngine>::strip_pdf_bit(doc))
        .expect("retained PDF document");
    for shared in [false, true] {
        let scenes = document.scenes.lock().unwrap();
        let (wanted, enabled, entered) = notified_wanted();
        let (notified, result) = std::thread::scope(|scope| {
            let pending = scope.spawn(|| {
                if shared {
                    engine
                        .render_shared_when(doc, request(), wanted)
                        .map(|image| image.is_none())
                } else {
                    engine
                        .render_when(doc, request(), wanted)
                        .map(|image| image.is_none())
                }
            });
            let notified = entered.recv_timeout(Duration::from_secs(5)).is_ok();
            enabled.store(false, Ordering::Release);
            drop(scenes);
            (notified, pending.join())
        });
        assert!(
            notified,
            "routed request did not enter its cancellation check"
        );
        assert!(
            result.unwrap().unwrap(),
            "router dropped a live cancellation predicate"
        );
        assert_no_work(&engine.pdf, &document);
    }
    engine.close(doc);
}

#[test]
fn cancelled_gpu_lock_waiter_returns_before_the_holder_releases() {
    let gpu = Arc::new(Mutex::new(Gpu::default()));
    let held = gpu.lock().unwrap();
    let enabled = Arc::new(AtomicBool::new(true));
    let flag = Arc::clone(&enabled);
    let wanted: Wanted = Arc::new(move || flag.load(Ordering::Acquire));
    let (sender, receiver) = mpsc::channel();
    let waiting_gpu = Arc::clone(&gpu);
    let waiting_check = Arc::clone(&wanted);
    let waiter = std::thread::spawn(move || {
        let got_lock = lock_gpu_while(&waiting_gpu, &waiting_check).is_some();
        sender.send(got_lock).unwrap();
    });
    std::thread::sleep(Duration::from_millis(30));
    assert!(
        receiver.try_recv().is_err(),
        "the waiter must still be blocked while the lock is held and live"
    );
    enabled.store(false, Ordering::Release);
    let got_lock = receiver
        .recv_timeout(Duration::from_secs(1))
        .expect("cancelled waiter must leave the GPU lock queue");
    assert!(!got_lock, "cancelled waiter must not take the GPU lock");
    drop(held);
    waiter.join().unwrap();
}

#[test]
fn cpu_policy_and_fallback_counters_never_wait_for_the_gpu_mutex() {
    let engine = Arc::new(PdfSceneEngine::new());
    let held = engine.gpu.lock().unwrap();
    let check: Wanted = Arc::new(|| true);
    let (sender, receiver) = mpsc::channel();
    let fallback_engine = Arc::clone(&engine);
    let fallback_check = Arc::clone(&check);
    let fallback = std::thread::spawn(move || {
        let attempt = fallback_engine.note_fallback("test", &fallback_check);
        assert!(matches!(attempt, GpuAttempt::Fallback));
        sender.send(()).unwrap();
    });
    assert!(
        receiver.recv_timeout(Duration::from_secs(1)).is_ok(),
        "fallback accounting must not wait for an in-flight GPU render"
    );
    let (sender, receiver) = mpsc::channel();
    let policy_engine = Arc::clone(&engine);
    let policy_check = Arc::clone(&check);
    let policy = std::thread::spawn(move || {
        let attempt = policy_engine.note_cpu_preferred(0, &policy_check);
        assert!(matches!(attempt, GpuAttempt::Fallback));
        sender.send(()).unwrap();
    });
    assert!(
        receiver.recv_timeout(Duration::from_secs(1)).is_ok(),
        "automatic CPU routing must not wait for the GPU mutex either"
    );
    assert_eq!(engine.gpu_policy_skips(), 1);
    drop(held);
    fallback.join().unwrap();
    policy.join().unwrap();
    assert_eq!(engine.gpu_counts(), (0, 1));
    assert_eq!(engine.gpu_policy_skips(), 1);
}
