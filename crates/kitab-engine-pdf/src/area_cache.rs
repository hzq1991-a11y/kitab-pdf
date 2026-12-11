//! Selected Area levels shared by CPU/GPU and distinct tiles of a compiled page.
use super::scene_flight::{FlightError, Joined, Outcome};
use super::*;
use kitab_pdf_scene::{Item, PageScene, Paint};
use std::sync::Weak;

// A separate, strict image-byte allowance plus a four-level count bound.
// Paths and other cloned geometry are count-bounded, not included in this allowance.
// Source scenes keep their existing 256 MiB image budget.
const AREA_CACHE_BYTES: usize = 64 << 20;
const AREA_CACHE_LEVELS: usize = 4;

struct AreaLevel {
    page: u32,
    source: Weak<PageScene>,
    scale: u64,
    scene: Arc<PageScene>,
    bytes: usize,
}

#[derive(Default)]
pub(super) struct AreaCache {
    levels: VecDeque<AreaLevel>,
    bytes: usize,
}

impl AreaCache {
    #[cfg(test)]
    pub(super) fn len(&self) -> usize {
        self.levels.len()
    }

    pub(super) fn remove_page(&mut self, page: u32) {
        self.levels.retain(|level| level.page != page);
        self.bytes = self.levels.iter().map(|level| level.bytes).sum();
    }

    pub(super) fn get(&mut self, source: &Arc<PageScene>, scale: f64) -> Option<Arc<PageScene>> {
        let index = self.levels.iter().position(|level| {
            level.scale == scale.to_bits() && level.source.ptr_eq(&Arc::downgrade(source))
        })?;
        let level = self.levels.remove(index)?;
        let scene = Arc::clone(&level.scene);
        self.levels.push_back(level);
        Some(scene)
    }

    pub(super) fn insert(
        &mut self,
        page: u32,
        source: &Arc<PageScene>,
        scale: f64,
        scene: Arc<PageScene>,
    ) {
        let bytes = image_bytes(&scene.items);
        // Never retain an oversized exception, even as the only level.
        if bytes > AREA_CACHE_BYTES {
            return;
        }
        while self.levels.len() >= AREA_CACHE_LEVELS || self.bytes + bytes > AREA_CACHE_BYTES {
            let Some(old) = self.levels.pop_front() else {
                break;
            };
            self.bytes -= old.bytes;
        }
        self.bytes += bytes;
        self.levels.push_back(AreaLevel {
            page,
            source: Arc::downgrade(source),
            scale: scale.to_bits(),
            scene,
            bytes,
        });
    }
}

pub(super) fn image_bytes(items: &[Item]) -> usize {
    items
        .iter()
        .map(|item| match item {
            Item::Image { rgba, .. } => rgba.len(),
            Item::Fill { paint, .. } | Item::Stroke { paint, .. } | Item::Glyph { paint, .. } => {
                match paint {
                    Paint::Image { rgba, .. } => rgba.len(),
                    _ => 0,
                }
            }
            Item::PushMask(mask) => image_bytes(&mask.items),
            _ => 0,
        })
        .fold(0usize, usize::saturating_add)
}

pub(super) fn area_scene_when(
    doc: &Doc,
    page: u32,
    source: Arc<PageScene>,
    scale: f64,
    settings: u64,
    check: &kitab_render_gpu::RenderCheck<'_>,
) -> Result<Option<Arc<PageScene>>, String> {
    if !check() {
        return Ok(None);
    }
    if settings & 12 != 8 {
        return Ok(Some(source));
    }
    let mut timing = pipeline_trace::Trace::new("area", doc, page, settings, scale);
    // Keep this lock through filtering, just as compilation does: concurrent tile
    // misses share one filter. No GPU lock is held, and settings updates stay atomic.
    let mut cache = timing
        .measure("area_lock_wait", || doc.scenes.lock())
        .map_err(|_| "scene cache lock is poisoned".to_string())?;
    if !check() {
        return Ok(None);
    }
    let current_source = cache.image_settings == settings
        && cache
            .pages
            .get(&page)
            .is_some_and(|cached| Arc::ptr_eq(&cached.scene, &source));
    if current_source && cache.pages[&page].info.image_bytes == 0 {
        return Ok(Some(source));
    }
    let enabled = std::env::var_os("KITAB_PDF_NO_AREA_CACHE").is_none();
    if current_source && enabled {
        if let Some(scene) = cache.area.get(&source, scale) {
            return Ok(check().then_some(scene));
        }
    }
    let Some(filtered) = timing.measure("area_filter", || {
        kitab_pdf_scene::sampling::area_scene_shared_with_check(&source, scale, check)
    }) else {
        return Ok(None);
    };
    if !check() {
        return Ok(None);
    }
    if current_source && enabled && !Arc::ptr_eq(&filtered, &source) {
        cache
            .area
            .insert(page, &source, scale, Arc::clone(&filtered));
    }
    if !check() {
        if current_source && enabled {
            cache.area.levels.retain(|level| {
                !(level.scale == scale.to_bits() && level.source.ptr_eq(&Arc::downgrade(&source)))
            });
            cache.area.bytes = cache.area.levels.iter().map(|level| level.bytes).sum();
        }
        return Ok(None);
    }
    Ok(Some(filtered))
}

/// Identity of one filter shared by every request for the same page, settings
/// revision, source allocation and exact scale.
///
/// The pointer is safe as a key only because the leading request keeps its
/// `Arc<PageScene>` alive for as long as the table entry exists: a different
/// allocation cannot reuse that address while the old one is still alive, and
/// `AreaCache` already identifies sources by `Arc::ptr_eq`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct AreaKey {
    page: u32,
    settings: u64,
    source: usize,
    scale: u64,
}

impl PdfSceneEngine {
    /// Share one Area filter between requests that would compute the same level.
    ///
    /// The scene cache lock is taken only to look a level up and to publish it;
    /// the filter itself runs outside it, so a slow scan no longer blocks another
    /// page's compilation, cache lookups or drawing.
    pub(super) fn shared_area(
        &self,
        doc: &Arc<Doc>,
        page: u32,
        source: Arc<PageScene>,
        scale: f64,
        settings: u64,
        wanted: Wanted,
    ) -> Result<Option<Arc<PageScene>>, String> {
        let revision = Arc::clone(&self.image_settings);
        let document = Arc::clone(doc);
        let check: Wanted = Arc::new(move || {
            !document.closed.load(Ordering::Acquire)
                && revision.load(Ordering::Acquire) == settings
                && wanted()
        });
        if std::env::var_os("KITAB_PDF_AREA_SERIAL").is_some() {
            return area_scene_when(doc, page, source, scale, settings, &|| check());
        }
        self.shared_area_inner(doc, page, source, scale, settings, check)
    }

    fn shared_area_inner(
        &self,
        doc: &Arc<Doc>,
        page: u32,
        source: Arc<PageScene>,
        scale: f64,
        settings: u64,
        check: Wanted,
    ) -> Result<Option<Arc<PageScene>>, String> {
        let mut timing = pipeline_trace::Trace::new("area", doc, page, settings, scale);
        // Only the Area scaling option filters; every other request keeps the
        // compiled scene untouched.
        if settings & 12 != 8 {
            return Ok(Some(source));
        }
        let enabled = std::env::var_os("KITAB_PDF_NO_AREA_CACHE").is_none();
        let key = AreaKey {
            page,
            settings,
            source: Arc::as_ptr(&source) as usize,
            scale: scale.to_bits(),
        };
        loop {
            if !check() {
                return Ok(None);
            }
            {
                let mut cache = timing
                    .measure("area_lock_wait", || doc.scenes.lock())
                    .map_err(|_| "scene cache lock is poisoned")?;
                if !check() {
                    return Ok(None);
                }
                let cached = cache
                    .pages
                    .get(&page)
                    .filter(|cached| Arc::ptr_eq(&cached.scene, &source));
                let current = cache.image_settings == settings && cached.is_some();
                let empty = cached.is_some_and(|cached| cached.info.image_bytes == 0);
                if current && empty {
                    return Ok(Some(source));
                }
                if enabled
                    && current
                    && let Some(scene) = cache.area.get(&source, scale)
                {
                    return Ok(check().then_some(scene));
                }
            }
            let result = match doc.area_flights.join(key, Arc::clone(&check)) {
                Joined::Waiter(waiter) => timing.measure("area_flight_wait", || waiter.wait()),
                Joined::Leader(leader) => {
                    let result: Outcome<PageScene> = (|| {
                        let _permit = timing
                            .measure("area_admission_wait", || {
                                self.area_admission.acquire(|| leader.wanted())
                            })
                            .ok_or(FlightError::Cancelled)?;
                        // A flight that finished while this one queued may already
                        // have published the same level.
                        let current = {
                            let mut cache = doc.scenes.lock().map_err(|_| {
                                FlightError::Failed("scene cache lock is poisoned".into())
                            })?;
                            if cache.image_settings != settings || !leader.wanted() {
                                return Err(FlightError::Cancelled);
                            }
                            let cached = cache
                                .pages
                                .get(&page)
                                .filter(|cached| Arc::ptr_eq(&cached.scene, &source));
                            let current = cached.is_some();
                            if current && cached.is_some_and(|cached| cached.info.image_bytes == 0)
                            {
                                return Ok(Arc::clone(&source));
                            }
                            if enabled
                                && current
                                && let Some(scene) = cache.area.get(&source, scale)
                            {
                                return Ok(scene);
                            }
                            current
                        };
                        #[cfg(test)]
                        if let Some(hook) = &doc.area_hook {
                            hook(page, scale);
                        }
                        // Image-only estimate: source-sized output plus temporary
                        // headroom. Geometry, weight tables and decoder scratch are
                        // deliberately not presented as a hard process-memory cap.
                        let source_bytes = if timing.enabled() {
                            image_bytes(&source.items)
                        } else {
                            0
                        };
                        let mut memory = self
                            .area_memory
                            .start(timing.enabled(), source_bytes.saturating_mul(2));
                        let filtered = timing
                            .measure("area_filter", || {
                                kitab_pdf_scene::sampling::area_scene_shared_with_check(
                                    &source,
                                    scale,
                                    &|| leader.wanted(),
                                )
                            })
                            .ok_or(FlightError::Cancelled)?;
                        let changed = !Arc::ptr_eq(&filtered, &source);
                        if timing.enabled() && changed {
                            memory.output(image_bytes(&filtered.items));
                        }
                        if current && enabled && changed {
                            let mut cache = doc.scenes.lock().map_err(|_| {
                                FlightError::Failed("scene cache lock is poisoned".into())
                            })?;
                            // The page may have been upgraded, evicted or the
                            // request superseded while the filter ran; a late
                            // result must never become the level of a new source.
                            if cache.image_settings == settings
                                && leader.wanted()
                                && cache
                                    .pages
                                    .get(&page)
                                    .is_some_and(|cached| Arc::ptr_eq(&cached.scene, &source))
                            {
                                cache
                                    .area
                                    .insert(page, &source, scale, Arc::clone(&filtered));
                            }
                        }
                        Ok(filtered)
                    })();
                    if timing.enabled() {
                        let source_bytes = image_bytes(&source.items);
                        let bytes = result.as_ref().map_or(0, |scene| image_bytes(&scene.items));
                        timing.memory(
                            source_bytes,
                            bytes,
                            source_bytes.saturating_mul(2),
                            self.area_memory.snapshot(),
                        );
                    }
                    let returned = Arc::new(result.clone());
                    leader.complete(result);
                    returned
                }
            };
            if !check() {
                return Ok(None);
            }
            match result.as_ref() {
                Ok(scene) => return Ok(Some(Arc::clone(scene))),
                Err(FlightError::Cancelled) => continue,
                Err(FlightError::Failed(error)) => return Err(error.clone()),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan() -> Arc<PageScene> {
        Arc::new(PageScene {
            width: 64.0,
            height: 64.0,
            items: vec![Item::Image {
                width: 64,
                height: 64,
                rgba: vec![127; 64 * 64 * 4],
                matrix: [1., 0., 0., 1., 0., 0.],
            }],
        })
    }

    #[test]
    fn exact_scale_source_identity_lru_and_strict_budget() {
        let source = scan();
        let other = scan();
        let mut cache = AreaCache::default();
        let output = scan();
        cache.insert(0, &source, 0.25, output.clone());
        assert!(Arc::ptr_eq(&cache.get(&source, 0.25).unwrap(), &output));
        assert!(cache.get(&other, 0.25).is_none());
        assert!(
            cache
                .get(&source, f64::from_bits(0.25f64.to_bits() + 1))
                .is_none()
        );
        for i in 1..=4 {
            cache.insert(i, &source, f64::from(i), scan());
        }
        assert!(cache.get(&source, 0.25).is_none());
        assert_eq!(cache.levels.len(), AREA_CACHE_LEVELS);
        cache.remove_page(2);
        assert_eq!(cache.bytes, 3 * 64 * 64 * 4);
        let huge = Arc::new(PageScene {
            width: 1.,
            height: 1.,
            items: vec![Item::Image {
                width: 1,
                height: 1,
                rgba: vec![0; AREA_CACHE_BYTES + 1],
                matrix: [1., 0., 0., 1., 0., 0.],
            }],
        });
        cache.insert(9, &other, 0.5, huge);
        assert_eq!(cache.levels.len(), 3);
        assert!(cache.bytes <= AREA_CACHE_BYTES);
    }

    use std::sync::Condvar;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    struct Gate {
        open: Mutex<bool>,
        changed: Condvar,
    }

    impl Gate {
        fn new() -> Self {
            Self {
                open: Mutex::new(false),
                changed: Condvar::new(),
            }
        }

        fn wait(&self) {
            let guard = self.open.lock().unwrap();
            let (guard, timeout) = self
                .changed
                .wait_timeout_while(guard, Duration::from_secs(10), |open| !*open)
                .unwrap();
            assert!(*guard && !timeout.timed_out(), "Area filter gate timed out");
        }

        fn release(&self) {
            *self.open.lock().unwrap() = true;
            self.changed.notify_all();
        }
    }

    type Hook = Arc<dyn Fn(u32, f64) + Send + Sync>;

    /// Full image decode with Area scaling: the only settings that filter.
    /// `set_image_render_settings` on a fresh engine publishes the options with
    /// the first settings revision (16), so the value compared by callers is 26.
    const AREA_OPTIONS: u64 = 2 | 8;
    const AREA: u64 = AREA_OPTIONS + 16;

    fn fixture(hook: Option<Hook>) -> (PdfSceneEngine, Arc<Doc>) {
        let engine = PdfSceneEngine::new();
        engine.set_image_render_settings(ImageRenderSettings {
            decode: ImageDecodeQuality::Full,
            scaling: ImageScaling::Area,
        });
        let published = engine.image_settings.load(Ordering::Acquire);
        assert_eq!((published & 15, published), (AREA_OPTIONS, AREA));
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../../dist/fixtures/01-text-outline.pdf");
        let (handle, _) = engine.open(&path, None).unwrap();
        let mut doc = engine.docs.lock().unwrap().remove(&handle).unwrap();
        Arc::get_mut(&mut doc).unwrap().area_hook = hook;
        (engine, doc)
    }

    /// Put `source` in the scene cache as page `page`, the state a real request
    /// reaches after compilation.
    fn install(doc: &Doc, page: u32, source: &Arc<PageScene>) {
        install_with(doc, page, source, AREA);
    }

    fn install_with(doc: &Doc, page: u32, source: &Arc<PageScene>, settings: u64) {
        let mut cache = doc.scenes.lock().unwrap();
        cache.image_settings = settings;
        cache.insert(
            page,
            Arc::clone(source),
            SceneInfo {
                detail: 1.0,
                scaled_images: 1,
                image_bytes: image_bytes(&source.items),
                ..SceneInfo::default()
            },
        );
    }

    fn gradient(width: u32, height: u32, seed: u8) -> Arc<PageScene> {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                rgba.extend_from_slice(&[
                    (x as u8).wrapping_mul(7).wrapping_add(seed),
                    (y as u8).wrapping_mul(13).wrapping_add(seed),
                    ((x + y) as u8).wrapping_mul(3).wrapping_add(seed),
                    255,
                ]);
            }
        }
        Arc::new(PageScene {
            width: width as f32,
            height: height as f32,
            items: vec![Item::Image {
                width,
                height,
                rgba,
                matrix: [1., 0., 0., 1., 0., 0.],
            }],
        })
    }

    fn digest(scene: &PageScene) -> (u64, usize) {
        fn image(
            width: u32,
            height: u32,
            rgba: &[u8],
            matrix: &[f32; 6],
            hash: &mut u64,
            bytes: &mut usize,
        ) {
            *bytes += rgba.len();
            for byte in width
                .to_le_bytes()
                .into_iter()
                .chain(height.to_le_bytes())
                .chain(
                    matrix
                        .iter()
                        .flat_map(|value| value.to_bits().to_le_bytes()),
                )
                .chain(rgba.iter().copied())
            {
                *hash = (*hash ^ u64::from(byte)).wrapping_mul(0x100000001b3);
            }
        }
        fn items(list: &[Item], hash: &mut u64, bytes: &mut usize) {
            for item in list {
                match item {
                    Item::Image {
                        width,
                        height,
                        rgba,
                        matrix,
                    } => image(*width, *height, rgba, matrix, hash, bytes),
                    Item::Fill { paint, .. }
                    | Item::Stroke { paint, .. }
                    | Item::Glyph { paint, .. } => {
                        if let Paint::Image {
                            width,
                            height,
                            rgba,
                            matrix,
                        } = paint
                        {
                            image(*width, *height, rgba, matrix, hash, bytes);
                        }
                    }
                    Item::PushMask(mask) => items(&mask.items, hash, bytes),
                    _ => {}
                }
            }
        }
        let (mut hash, mut bytes) = (0xcbf29ce484222325u64, 0);
        items(&scene.items, &mut hash, &mut bytes);
        (hash, bytes)
    }

    fn spin_until(check: impl Fn() -> bool) {
        let start = Instant::now();
        while !check() {
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "condition timed out"
            );
            std::thread::yield_now();
        }
    }

    fn key(page: u32, source: &Arc<PageScene>, scale: f64) -> AreaKey {
        AreaKey {
            page,
            settings: AREA,
            source: Arc::as_ptr(source) as usize,
            scale: scale.to_bits(),
        }
    }

    #[test]
    fn shared_area_filters_once_for_one_key_and_publishes_one_level() {
        let gate = Arc::new(Gate::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let (engine, doc) = fixture(Some({
            let gate = Arc::clone(&gate);
            let calls = Arc::clone(&calls);
            Arc::new(move |_, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                gate.wait();
            })
        }));
        let source = gradient(64, 64, 0);
        install(&doc, 0, &source);
        let flight = key(0, &source, 0.5);
        let results = std::thread::scope(|scope| {
            let jobs: Vec<_> = (0..4)
                .map(|_| {
                    let engine = &engine;
                    let doc = &doc;
                    let source = Arc::clone(&source);
                    scope.spawn(move || {
                        engine.shared_area(doc, 0, source, 0.5, AREA, Arc::new(|| true))
                    })
                })
                .collect();
            spin_until(|| doc.area_flights.subscribers(&flight) == 4);
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            gate.release();
            jobs.into_iter()
                .map(|job| job.join().unwrap().unwrap().unwrap())
                .collect::<Vec<_>>()
        });
        let expected = digest(&kitab_pdf_scene::sampling::area_scene(&source, 0.5));
        for scene in &results {
            assert_eq!(digest(scene), expected);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        let mut cache = doc.scenes.lock().unwrap();
        assert!(cache.area.get(&source, 0.5).is_some());
        assert_eq!(cache.area.len(), 1);
    }

    #[test]
    fn shared_area_matches_the_serial_filter_byte_for_byte() {
        let (engine, doc) = fixture(None);
        let source = gradient(64, 64, 3);
        install(&doc, 0, &source);
        let expected = digest(&kitab_pdf_scene::sampling::area_scene(&source, 0.5));
        let shared = engine
            .shared_area(&doc, 0, Arc::clone(&source), 0.5, AREA, Arc::new(|| true))
            .unwrap()
            .unwrap();
        assert_eq!(digest(&shared), expected);
        let serial = area_scene_when(&doc, 0, Arc::clone(&source), 0.5, AREA, &|| true)
            .unwrap()
            .unwrap();
        assert_eq!(digest(&serial), expected);
    }

    #[test]
    fn noop_area_reuses_each_source_without_charging_a_derived_level() {
        let (engine, doc) = fixture(Some(Arc::new(|_, _| {})));
        let source = gradient(64, 64, 3);
        let replacement = gradient(64, 64, 4);
        for source in [&source, &replacement] {
            install(&doc, 0, source);
            for scale in [1., 2., 16.] {
                let shared = engine
                    .shared_area(&doc, 0, Arc::clone(source), scale, AREA, Arc::new(|| true))
                    .unwrap()
                    .unwrap();
                let serial = area_scene_when(&doc, 0, Arc::clone(source), scale, AREA, &|| true)
                    .unwrap()
                    .unwrap();
                assert!(Arc::ptr_eq(source, &shared));
                assert!(Arc::ptr_eq(source, &serial));
            }
        }
        let cache = doc.scenes.lock().unwrap();
        assert_eq!(cache.area.len(), 0);
        assert_eq!(cache.area.bytes, 0);
    }

    #[test]
    fn noop_area_still_observes_cancel_close_and_settings_revision() {
        for reason in 0..3 {
            let (engine, doc) = fixture(None);
            let source = gradient(64, 64, 6);
            install(&doc, 0, &source);
            if reason == 1 {
                doc.closed.store(true, Ordering::Release);
            }
            if reason == 2 {
                engine.image_settings.store(AREA + 16, Ordering::Release);
            }
            assert!(
                engine
                    .shared_area(&doc, 0, source, 2., AREA, Arc::new(move || reason != 0))
                    .unwrap()
                    .is_none()
            );
            assert_eq!(doc.scenes.lock().unwrap().area.len(), 0);
        }
        let (engine, doc) = fixture(None);
        let source = gradient(64, 64, 7);
        install(&doc, 0, &source);
        let checks = Arc::new(AtomicUsize::new(0));
        assert!(
            engine
                .shared_area(&doc, 0, source, 2., AREA, {
                    let checks = Arc::clone(&checks);
                    Arc::new(move || checks.fetch_add(1, Ordering::Relaxed) < 4)
                })
                .unwrap()
                .is_none()
        );
        assert!(checks.load(Ordering::Relaxed) > 4);
        assert_eq!(doc.scenes.lock().unwrap().area.len(), 0);
    }

    #[test]
    fn non_area_scaling_returns_the_compiled_scene_untouched() {
        let (engine, doc) = fixture(None);
        engine.set_image_render_settings(ImageRenderSettings {
            decode: ImageDecodeQuality::Full,
            scaling: ImageScaling::Bilinear,
        });
        let bilinear = engine.image_settings.load(Ordering::Acquire);
        assert_eq!(bilinear & 12, 0);
        let source = gradient(64, 64, 8);
        install_with(&doc, 0, &source, bilinear);
        // Bit 3 clear means no filter and no level published.
        let returned = engine
            .shared_area(
                &doc,
                0,
                Arc::clone(&source),
                0.5,
                bilinear,
                Arc::new(|| true),
            )
            .unwrap()
            .unwrap();
        assert!(Arc::ptr_eq(&returned, &source));
        assert_eq!(doc.scenes.lock().unwrap().area.len(), 0);
    }

    #[test]
    fn replacing_the_source_while_filtering_does_not_publish_a_stale_level() {
        let gate = Arc::new(Gate::new());
        let entered = Arc::new(AtomicBool::new(false));
        let (engine, doc) = fixture(Some({
            let gate = Arc::clone(&gate);
            let entered = Arc::clone(&entered);
            Arc::new(move |_, _| {
                entered.store(true, Ordering::Release);
                gate.wait();
            })
        }));
        let source = gradient(64, 64, 1);
        install(&doc, 0, &source);
        std::thread::scope(|scope| {
            let pending = scope.spawn(|| {
                engine.shared_area(&doc, 0, Arc::clone(&source), 0.5, AREA, Arc::new(|| true))
            });
            spin_until(|| entered.load(Ordering::Acquire));
            let replacement = gradient(64, 64, 2);
            install(&doc, 0, &replacement);
            gate.release();
            let filtered = pending.join().unwrap().unwrap().unwrap();
            assert_eq!(
                digest(&filtered),
                digest(&kitab_pdf_scene::sampling::area_scene(&source, 0.5))
            );
            let mut cache = doc.scenes.lock().unwrap();
            assert!(cache.area.get(&source, 0.5).is_none());
            assert!(cache.area.get(&replacement, 0.5).is_none());
        });
    }

    #[test]
    fn settings_change_or_close_during_a_filter_cancels_without_publishing() {
        for close in [false, true] {
            let gate = Arc::new(Gate::new());
            let entered = Arc::new(AtomicBool::new(false));
            let (engine, doc) = fixture(Some({
                let gate = Arc::clone(&gate);
                let entered = Arc::clone(&entered);
                Arc::new(move |_, _| {
                    entered.store(true, Ordering::Release);
                    gate.wait();
                })
            }));
            let source = gradient(64, 64, 4);
            install(&doc, 0, &source);
            std::thread::scope(|scope| {
                let pending = scope.spawn(|| {
                    engine.shared_area(&doc, 0, Arc::clone(&source), 0.5, AREA, Arc::new(|| true))
                });
                spin_until(|| entered.load(Ordering::Acquire));
                if close {
                    doc.closed.store(true, Ordering::Release);
                } else {
                    engine.image_settings.store(AREA + 16, Ordering::Release);
                }
                gate.release();
                assert!(pending.join().unwrap().unwrap().is_none());
            });
            assert!(doc.scenes.lock().unwrap().area.get(&source, 0.5).is_none());
        }
    }

    #[test]
    fn all_cancelled_requests_stop_the_filter_and_a_later_request_recomputes() {
        let gate = Arc::new(Gate::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(AtomicBool::new(false));
        let (engine, doc) = fixture(Some({
            let gate = Arc::clone(&gate);
            let calls = Arc::clone(&calls);
            let entered = Arc::clone(&entered);
            Arc::new(move |_, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                entered.store(true, Ordering::Release);
                gate.wait();
            })
        }));
        let source = gradient(64, 64, 5);
        install(&doc, 0, &source);
        let live = Arc::new(AtomicBool::new(true));
        let wanted: Wanted = {
            let live = Arc::clone(&live);
            Arc::new(move || live.load(Ordering::Acquire))
        };
        std::thread::scope(|scope| {
            let pending =
                scope.spawn(|| engine.shared_area(&doc, 0, Arc::clone(&source), 0.5, AREA, wanted));
            spin_until(|| entered.load(Ordering::Acquire));
            live.store(false, Ordering::Release);
            gate.release();
            assert!(pending.join().unwrap().unwrap().is_none());
        });
        assert!(doc.scenes.lock().unwrap().area.get(&source, 0.5).is_none());
        let again = engine
            .shared_area(&doc, 0, Arc::clone(&source), 0.5, AREA, Arc::new(|| true))
            .unwrap()
            .unwrap();
        assert_eq!(
            digest(&again),
            digest(&kitab_pdf_scene::sampling::area_scene(&source, 0.5))
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn area_admission_caps_parallel_filters() {
        let gate = Arc::new(Gate::new());
        let active = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let (engine, doc) = fixture(Some({
            let gate = Arc::clone(&gate);
            let active = Arc::clone(&active);
            let peak = Arc::clone(&peak);
            let calls = Arc::clone(&calls);
            Arc::new(move |_, _| {
                calls.fetch_add(1, Ordering::SeqCst);
                let now = active.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(now, Ordering::SeqCst);
                gate.wait();
                active.fetch_sub(1, Ordering::SeqCst);
            })
        }));
        let sources: Vec<_> = (0..5).map(|seed| gradient(64, 64, seed)).collect();
        for (page, source) in sources.iter().enumerate() {
            install(&doc, page as u32, source);
        }
        std::thread::scope(|scope| {
            let jobs: Vec<_> = sources
                .iter()
                .enumerate()
                .map(|(page, source)| {
                    let engine = &engine;
                    let doc = &doc;
                    let source = Arc::clone(source);
                    scope.spawn(move || {
                        engine.shared_area(
                            doc,
                            page as u32,
                            source,
                            0.5 + page as f64 * 0.1,
                            AREA,
                            Arc::new(|| true),
                        )
                    })
                })
                .collect();
            spin_until(|| calls.load(Ordering::SeqCst) == super::AREA_ADMISSION);
            // Give a filter that was wrongly admitted time to reach the hook.
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(
                active.load(Ordering::SeqCst),
                super::AREA_ADMISSION,
                "more filters entered than the admission cap allows"
            );
            gate.release();
            for job in jobs {
                assert!(job.join().unwrap().unwrap().is_some());
            }
        });
        assert_eq!(peak.load(Ordering::SeqCst), super::AREA_ADMISSION);
        assert_eq!(calls.load(Ordering::SeqCst), 5);
    }

    #[test]
    fn different_sources_or_scales_do_not_share_a_key() {
        let (engine, doc) = fixture(None);
        let first = gradient(64, 64, 6);
        let second = gradient(64, 64, 7);
        install(&doc, 0, &first);
        assert_ne!(
            key(0, &first, 0.5),
            AreaKey {
                scale: 0.5000001f64.to_bits(),
                ..key(0, &first, 0.5)
            }
        );
        assert_ne!(key(0, &first, 0.5), key(0, &second, 0.5));
        let cached = engine
            .shared_area(&doc, 0, Arc::clone(&first), 0.5, AREA, Arc::new(|| true))
            .unwrap()
            .unwrap();
        // A source that is no longer the cached page scene is prepared for this
        // caller but must not become a level of the page that replaced it.
        let stranger = engine
            .shared_area(&doc, 0, Arc::clone(&second), 0.5, AREA, Arc::new(|| true))
            .unwrap()
            .unwrap();
        assert_eq!(
            digest(&cached),
            digest(&kitab_pdf_scene::sampling::area_scene(&first, 0.5))
        );
        assert_eq!(
            digest(&stranger),
            digest(&kitab_pdf_scene::sampling::area_scene(&second, 0.5))
        );
        let mut cache = doc.scenes.lock().unwrap();
        assert!(cache.area.get(&first, 0.5).is_some());
        assert!(cache.area.get(&second, 0.5).is_none());
    }
}
