use super::*;
use std::sync::{Condvar, atomic::AtomicUsize};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Gate {
    open: Mutex<bool>,
    changed: Condvar,
}
impl Gate {
    fn wait(&self) {
        let guard = self.open.lock().unwrap();
        let (guard, timeout) = self
            .changed
            .wait_timeout_while(guard, Duration::from_secs(10), |open| !*open)
            .unwrap();
        assert!(*guard && !timeout.timed_out(), "compile gate timeout");
    }
    fn release(&self) {
        *self.open.lock().unwrap() = true;
        self.changed.notify_all();
    }
}
fn fixture(hook: Arc<dyn Fn(u32, f32) + Send + Sync>) -> (PdfSceneEngine, Arc<Doc>) {
    let engine = PdfSceneEngine::new();
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../dist/fixtures/01-text-outline.pdf");
    let (handle, _) = engine.open(&path, None).unwrap();
    let mut doc = engine.docs.lock().unwrap().remove(&handle).unwrap();
    Arc::get_mut(&mut doc).unwrap().compile_hook = Some(hook);
    (engine, doc)
}
fn spin_until(check: impl Fn() -> bool) {
    let start = Instant::now();
    while !check() {
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "notification timeout"
        );
        std::thread::yield_now();
    }
}
fn yes() -> Wanted {
    Arc::new(|| true)
}

#[test]
fn new_revision_publishes_before_old_work_finishes() {
    let gate = Arc::new(Gate::default());
    let calls = Arc::new(AtomicUsize::new(0));
    let (engine, doc) = fixture({
        let gate = gate.clone();
        let calls = calls.clone();
        Arc::new(move |_, _| {
            if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                gate.wait();
            }
        })
    });
    std::thread::scope(|scope| {
        let old = scope.spawn(|| engine.shared_scene(&doc, 0, 1., 0, yes()));
        spin_until(|| calls.load(Ordering::SeqCst) == 1);
        engine.image_settings.store(16, Ordering::Release);
        let current = scope
            .spawn(|| engine.shared_scene(&doc, 0, 4., 16, yes()))
            .join()
            .unwrap()
            .unwrap()
            .unwrap();
        {
            let cache = doc.scenes.lock().unwrap();
            assert_eq!(cache.image_settings, 16);
            assert!(Arc::ptr_eq(&cache.pages[&0].scene, &current));
        }
        // A current-revision diagnostic must also survive old completion.
        doc.unsupported_pages
            .lock()
            .unwrap()
            .insert(1, "current sentinel");
        gate.release();
        assert!(old.join().unwrap().unwrap().is_none());
        let cache = doc.scenes.lock().unwrap();
        assert_eq!(cache.image_settings, 16);
        assert_eq!(cache.pages[&0].info.detail, 4.);
        assert!(Arc::ptr_eq(&cache.pages[&0].scene, &current));
        let diagnostics = doc.unsupported_pages.lock().unwrap();
        assert_eq!(diagnostics.len(), 1);
        assert_eq!(diagnostics[&1], "current sentinel");
    });
    assert_eq!(calls.load(Ordering::SeqCst), 2);
}

#[test]
fn admission_recheck_observes_newly_published_diagnostics() {
    let calls = Arc::new(AtomicUsize::new(0));
    let (engine, doc) = fixture({
        let calls = calls.clone();
        Arc::new(move |_, _| {
            calls.fetch_add(1, Ordering::SeqCst);
        })
    });
    let a = engine.scene_admission.acquire(|| true).unwrap();
    let b = engine.scene_admission.acquire(|| true).unwrap();
    std::thread::scope(|scope| {
        let pending = scope.spawn(|| engine.shared_scene(&doc, 0, 1., 0, yes()));
        spin_until(|| doc.scene_flights.subscribers(&(0, 0)) == 1);
        doc.unsupported_pages
            .lock()
            .unwrap()
            .insert(0, "published while waiting");
        drop(a);
        drop(b);
        assert_eq!(
            pending.join().unwrap().unwrap_err(),
            "native PDF page requires fallback: published while waiting"
        );
    });
    assert_eq!(calls.load(Ordering::SeqCst), 0);
    assert!(doc.scenes.lock().unwrap().pages.is_empty());
}

#[test]
fn same_key_shares_compile_and_leader_cancellation_keeps_waiter_alive() {
    let gate = Arc::new(Gate::default());
    let calls = Arc::new(AtomicUsize::new(0));
    let (engine, doc) = fixture({
        let gate = gate.clone();
        let calls = calls.clone();
        Arc::new(move |_, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            gate.wait();
        })
    });
    let live = Arc::new(AtomicBool::new(true));
    let leader_check: Wanted = {
        let live = live.clone();
        Arc::new(move || live.load(Ordering::Acquire))
    };
    std::thread::scope(|s| {
        let first = s.spawn(|| engine.shared_scene(&doc, 0, 1., 0, leader_check));
        spin_until(|| calls.load(Ordering::SeqCst) == 1);
        let second = s.spawn(|| engine.shared_scene(&doc, 0, 1., 0, yes()));
        spin_until(|| doc.scene_flights.subscribers(&(0, 0)) == 2);
        live.store(false, Ordering::Release);
        gate.release();
        assert!(first.join().unwrap().unwrap().is_none());
        let result = second.join().unwrap().unwrap().unwrap();
        assert!(Arc::ptr_eq(
            &result,
            &doc.scenes.lock().unwrap().pages[&0].scene
        ));
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[test]
fn different_pages_overlap_but_only_two_compiles_are_admitted() {
    let gate = Arc::new(Gate::default());
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let (engine, doc) = fixture({
        let gate = gate.clone();
        let active = active.clone();
        let peak = peak.clone();
        Arc::new(move |_, _| {
            let count = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(count, Ordering::SeqCst);
            gate.wait();
            active.fetch_sub(1, Ordering::SeqCst);
        })
    });
    std::thread::scope(|s| {
        let jobs: Vec<_> = (0..4)
            .map(|page| {
                let engine = &engine;
                let doc = &doc;
                s.spawn(move || engine.shared_scene(doc, page, 1., 0, yes()))
            })
            .collect();
        spin_until(|| active.load(Ordering::SeqCst) == 2);
        // All four have joined; the other two must wait at admission.
        spin_until(|| (0..4).all(|p| doc.scene_flights.subscribers(&(p, 0)) == 1));
        assert_eq!(active.load(Ordering::SeqCst), 2);
        gate.release();
        for job in jobs {
            assert!(job.join().unwrap().unwrap().is_some());
        }
    });
    assert_eq!(peak.load(Ordering::SeqCst), 2);
}

#[test]
fn old_revision_and_closed_document_do_not_publish_after_compile() {
    for close in [false, true] {
        let gate = Arc::new(Gate::default());
        let entered = Arc::new(AtomicBool::new(false));
        let (engine, doc) = fixture({
            let gate = gate.clone();
            let entered = entered.clone();
            Arc::new(move |_, _| {
                entered.store(true, Ordering::Release);
                gate.wait();
            })
        });
        std::thread::scope(|s| {
            let pending = s.spawn(|| engine.shared_scene(&doc, 0, 1., 0, yes()));
            spin_until(|| entered.load(Ordering::Acquire));
            if close {
                doc.closed.store(true, Ordering::Release);
            } else {
                engine.image_settings.store(16, Ordering::Release);
            }
            gate.release();
            assert!(pending.join().unwrap().unwrap().is_none());
        });
        assert!(doc.scenes.lock().unwrap().pages.is_empty());
        assert!(doc.unsupported_pages.lock().unwrap().is_empty());
    }
}

#[test]
fn high_detail_waiter_retries_low_flight_and_active_waiter_retries_cancelled_flight() {
    for cancelled in [false, true] {
        let calls = Arc::new(AtomicUsize::new(0));
        let (engine, doc) = fixture({
            let calls = calls.clone();
            Arc::new(move |_, _| {
                calls.fetch_add(1, Ordering::SeqCst);
            })
        });
        let Joined::Leader(leader) = doc.scene_flights.join((0, 0), yes()) else {
            panic!("leader")
        };
        std::thread::scope(|s| {
            let waiting = s.spawn(|| engine.shared_scene(&doc, 0, 8., 0, yes()));
            spin_until(|| doc.scene_flights.subscribers(&(0, 0)) == 2);
            if cancelled {
                leader.complete(Err(FlightError::Cancelled));
            } else {
                let scene = Arc::new(kitab_pdf_scene::PageScene {
                    width: 10.,
                    height: 10.,
                    items: vec![],
                });
                let info = SceneInfo {
                    detail: 1.,
                    scaled_images: 1,
                    ..SceneInfo::default()
                };
                doc.scenes.lock().unwrap().insert(0, scene.clone(), info);
                leader.complete(Ok(Arc::new(CachedScene { scene, info })));
            }
            assert!(waiting.join().unwrap().unwrap().is_some());
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(doc.scenes.lock().unwrap().pages[&0].info.detail, 8.);
    }
}

#[test]
fn cancelled_waiter_leaves_leader_and_cache_intact() {
    let gate = Arc::new(Gate::default());
    let calls = Arc::new(AtomicUsize::new(0));
    let (engine, doc) = fixture({
        let gate = gate.clone();
        let calls = calls.clone();
        Arc::new(move |_, _| {
            calls.fetch_add(1, Ordering::SeqCst);
            gate.wait();
        })
    });
    let live = Arc::new(AtomicBool::new(true));
    let wanted: Wanted = {
        let live = live.clone();
        Arc::new(move || live.load(Ordering::Acquire))
    };
    std::thread::scope(|s| {
        let leader = s.spawn(|| engine.shared_scene(&doc, 0, 1., 0, yes()));
        spin_until(|| calls.load(Ordering::SeqCst) == 1);
        let waiter = s.spawn(|| engine.shared_scene(&doc, 0, 1., 0, wanted));
        spin_until(|| doc.scene_flights.subscribers(&(0, 0)) == 2);
        live.store(false, Ordering::Release);
        assert!(waiter.join().unwrap().unwrap().is_none());
        gate.release();
        assert!(leader.join().unwrap().unwrap().is_some());
    });
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(doc.scenes.lock().unwrap().pages.contains_key(&0));
}

#[test]
fn compile_entry_cancellation_publishes_nothing_and_a_live_waiter_still_compiles() {
    let calls = Arc::new(AtomicUsize::new(0));
    let (engine, doc) = fixture({
        let calls = calls.clone();
        Arc::new(move |_, _| {
            calls.fetch_add(1, Ordering::SeqCst);
        })
    });
    // Demand disappears once compilation was admitted but before it recorded
    // anything; a second subscriber still wants the page.
    let live = Arc::new(AtomicBool::new(true));
    let leader_check: Wanted = {
        let live = live.clone();
        Arc::new(move || live.load(Ordering::Acquire))
    };
    std::thread::scope(|scope| {
        let cancelled = scope.spawn(|| engine.shared_scene(&doc, 0, 1., 0, leader_check));
        spin_until(|| calls.load(Ordering::SeqCst) == 1);
        live.store(false, Ordering::Release);
        let waiter = scope.spawn(|| engine.shared_scene(&doc, 0, 1., 0, yes()));
        assert!(cancelled.join().unwrap().unwrap().is_none());
        let scene = waiter.join().unwrap().unwrap().unwrap();
        assert!(Arc::ptr_eq(
            &scene,
            &doc.scenes.lock().unwrap().pages[&0].scene
        ));
    });
    assert_eq!(calls.load(Ordering::SeqCst), 2, "one cancelled, one live");
    let cache = doc.scenes.lock().unwrap();
    assert!(cache.pages.contains_key(&0));
    assert!(doc.unsupported_pages.lock().unwrap().is_empty());
}

#[test]
fn quality_predicate_and_source_bounds_are_identity_safe() {
    let scene = Arc::new(kitab_pdf_scene::PageScene {
        width: 100.,
        height: 100.,
        items: vec![],
    });
    let cached = CachedScene {
        scene: scene.clone(),
        info: SceneInfo {
            detail: 1.,
            scaled_images: 1,
            ..SceneInfo::default()
        },
    };
    assert!(!adequate(&cached, 4.));
    assert!(adequate(&cached, 0.5));
    let native = CachedScene {
        scene,
        info: SceneInfo {
            detail: 1.,
            scaled_images: 0,
            ..SceneInfo::default()
        },
    };
    assert!(adequate(&native, f32::INFINITY));
    let (_, doc) = fixture(Arc::new(|_, _| {}));
    use kitab_pdf_scene::kurbo::{Rect, Shape};
    use kitab_pdf_scene::{Color, FillRule, Item, Paint};
    let make = |x| {
        Arc::new(kitab_pdf_scene::PageScene {
            width: 100.,
            height: 100.,
            items: (0..20_000)
                .map(|_| Item::Fill {
                    path: Rect::new(x, 0., x + 1., 1.).to_path(0.1),
                    paint: Paint::Solid(Color::from_rgba8(0, 0, 0, 255)),
                    rule: FillRule::NonZero,
                })
                .collect(),
        })
    };
    let a = make(0.);
    let b = make(30.);
    let ba = tile_index(&doc, 0, &a).unwrap();
    let bb = tile_index(&doc, 0, &b).unwrap();
    assert!(!Arc::ptr_eq(&ba, &bb));
    let probe = Rect::new(0.5, 0.5, 1.5, 1.5);
    assert!(!ba.plan(&a, probe).unwrap().is_empty());
    assert!(bb.plan(&b, probe).unwrap().is_empty());
    assert!(Arc::ptr_eq(&bb, &tile_index(&doc, 0, &b).unwrap()));
}
