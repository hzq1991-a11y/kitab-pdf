//! Deep-zoom CPU geometry, detail upgrades, and shared scene compilation.

#[test]
fn area_cache_reuses_concurrent_requests_and_invalidates_on_source_replacement() {
    let doc = fixture_doc();
    let source = Arc::new(PageScene {
        width: 64.,
        height: 64.,
        items: vec![Item::Image {
            width: 64,
            height: 64,
            rgba: vec![127; 64 * 64 * 4],
            matrix: [1., 0., 0., 1., 0., 0.],
        }],
    });
    let info = SceneInfo {
        image_bytes: 64 * 64 * 4,
        ..SceneInfo::default()
    };
    {
        let mut cache = doc.scenes.lock().unwrap();
        cache.image_settings = 8;
        cache.insert(0, source.clone(), info);
    }
    let results = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    area_scene_when(&doc, 0, source.clone(), 0.25, 8, &|| true)
                        .unwrap()
                        .unwrap()
                })
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().unwrap())
            .collect::<Vec<_>>()
    });
    assert!(results.iter().all(|scene| Arc::ptr_eq(scene, &results[0])));
    let fresh = Arc::new(kitab_pdf_scene::sampling::area_scene(&source, 0.25));
    let cache = ImagePixmapCache::default();
    assert_eq!(
        render_page_bitmap(&fresh, 0.25, 0, &cache).bgra,
        render_page_bitmap(&results[0], 0.25, 0, &cache).bgra
    );
    assert!(
        area_scene_when(&doc, 0, source.clone(), 0.25, 8, &|| false)
            .unwrap()
            .is_none()
    );
    let calls = std::sync::atomic::AtomicUsize::new(0);
    assert!(
        area_scene_when(&doc, 0, source.clone(), 0.5, 8, &|| {
            calls.fetch_add(1, Ordering::Relaxed) < 6
        })
        .unwrap()
        .is_none()
    );
    {
        let mut cache = doc.scenes.lock().unwrap();
        assert_eq!(cache.area.len(), 1);
        assert!(cache.area.get(&source, 0.5).is_none());
        cache.insert(0, source.clone(), info);
    }
    // Discover the successful cold path's checkpoint count rather than tying this
    // regression to the number of items, rows or implementation checkpoints.
    let successful_checks = std::sync::atomic::AtomicUsize::new(0);
    area_scene_when(&doc, 0, source.clone(), 0.5, 8, &|| {
        successful_checks.fetch_add(1, Ordering::Relaxed);
        true
    })
    .unwrap()
    .unwrap();
    let successful_checks = successful_checks.load(Ordering::Relaxed);
    doc.scenes.lock().unwrap().insert(0, source.clone(), info);
    let checks = std::sync::atomic::AtomicUsize::new(0);
    assert!(
        area_scene_when(&doc, 0, source.clone(), 0.5, 8, &|| {
            checks.fetch_add(1, Ordering::Relaxed) + 1 < successful_checks
        })
        .unwrap()
        .is_none()
    );
    assert_eq!(checks.load(Ordering::Relaxed), successful_checks);
    {
        let mut cache = doc.scenes.lock().unwrap();
        assert_eq!(
            cache.area.len(),
            0,
            "final cancellation must roll back publication"
        );
        assert!(cache.area.get(&source, 0.5).is_none());
    }
    let completed = area_scene_when(&doc, 0, source.clone(), 0.5, 8, &|| true)
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(
        &completed,
        &area_scene_when(&doc, 0, source.clone(), 0.5, 8, &|| true)
            .unwrap()
            .unwrap()
    ));
    let mut replacement = source.as_ref().clone();
    let Item::Image { rgba, .. } = &mut replacement.items[0] else {
        unreachable!();
    };
    rgba.fill(255);
    let replacement = Arc::new(replacement);
    doc.scenes
        .lock()
        .unwrap()
        .insert(0, replacement.clone(), info);
    {
        let mut cache = doc.scenes.lock().unwrap();
        assert_eq!(cache.area.len(), 0);
        assert!(cache.area.get(&source, 0.25).is_none());
    }
    let replaced = area_scene_when(&doc, 0, replacement.clone(), 0.25, 8, &|| true)
        .unwrap()
        .unwrap();
    assert!(!Arc::ptr_eq(&replaced, &results[0]));
    let replacement_fresh = kitab_pdf_scene::sampling::area_scene(&replacement, 0.25);
    assert_eq!(replaced.as_ref(), &replacement_fresh);
    assert_ne!(replaced.as_ref(), results[0].as_ref());
    // An in-flight old source may finish, but must not publish over the replacement.
    let old = area_scene_when(&doc, 0, source.clone(), 0.25, 8, &|| true)
        .unwrap()
        .unwrap();
    assert_eq!(old.as_ref(), fresh.as_ref());
    {
        let mut cache = doc.scenes.lock().unwrap();
        assert_eq!(cache.area.len(), 1);
        assert!(cache.area.get(&source, 0.25).is_none());
        assert!(Arc::ptr_eq(
            &cache.area.get(&replacement, 0.25).unwrap(),
            &replaced
        ));
    }
    // Revision reset clears every derived level together with its source.
    compiled_scene_with_settings_when(&doc, 0, 1., 24, &|| true)
        .unwrap()
        .unwrap();
    assert_eq!(doc.scenes.lock().unwrap().area.len(), 0);
    // The PDF fixture can be vector-only; install an image source under the new
    // revision so reuse must go through the derived cache, not the no-image fast path.
    let revised = Arc::new(replacement.as_ref().clone());
    doc.scenes.lock().unwrap().insert(0, revised.clone(), info);
    let revised_area = area_scene_when(&doc, 0, revised.clone(), 0.25, 24, &|| true)
        .unwrap()
        .unwrap();
    assert!(Arc::ptr_eq(
        &revised_area,
        &area_scene_when(&doc, 0, revised.clone(), 0.25, 24, &|| true)
            .unwrap()
            .unwrap()
    ));
    let revised_levels = doc.scenes.lock().unwrap().area.len();
    assert_eq!(revised_levels, 1);
    assert!(
        area_scene_when(&doc, 0, replacement, 0.25, 8, &|| false)
            .unwrap()
            .is_none()
    );
    let mut cache = doc.scenes.lock().unwrap();
    assert_eq!(cache.image_settings, 24);
    assert_eq!(cache.area.len(), revised_levels);
    assert!(cache.area.get(&source, 0.25).is_none());
    assert!(Arc::ptr_eq(&cache.pages[&0].scene, &revised));
}

#[test]
fn image_settings_revision_invalidates_even_source_resolution_scenes() {
    let doc = fixture_doc();
    let first = compiled_scene_with_settings_when(&doc, 0, 1.0, 0, &|| true)
        .unwrap()
        .unwrap();
    let second = compiled_scene_with_settings_when(&doc, 0, 1.0, 9, &|| true)
        .unwrap()
        .unwrap();
    assert!(!Arc::ptr_eq(&first, &second));
    let cache = doc.scenes.lock().unwrap();
    assert_eq!(cache.image_settings, 9);
    assert_eq!(cache.pages[&0].info.detail, 2.0);
}

#[test]
fn settings_updates_do_not_wait_for_scene_or_gpu_locks_and_avoid_aba() {
    let engine = PdfSceneEngine::new();
    let doc = fixture_doc();
    let _scenes = doc.scenes.lock().unwrap();
    let _gpu = engine.gpu.lock().unwrap();
    let initial = engine.image_settings.load(Ordering::Acquire);
    engine.set_image_render_settings(ImageRenderSettings {
        decode: ImageDecodeQuality::High,
        scaling: ImageScaling::Nearest,
    });
    let high = engine.image_settings.load(Ordering::Acquire);
    assert_ne!(initial, high);
    assert_eq!(image_detail(4.0, high), 8.0);
    assert_ne!(high & 4, 0);
    engine.set_image_render_settings(ImageRenderSettings::default());
    let restored = engine.image_settings.load(Ordering::Acquire);
    assert_ne!(
        initial, restored,
        "returning to defaults must not revive old requests"
    );
    engine.set_image_render_settings(ImageRenderSettings::default());
    assert_eq!(engine.image_settings.load(Ordering::Acquire), restored);
    assert_eq!(image_detail(4.0, 2), f32::INFINITY);
}

#[test]
fn cancelled_old_settings_cannot_replace_the_new_scene_cache() {
    let doc = fixture_doc();
    let latest = compiled_scene_with_settings_when(&doc, 0, 1.0, 9, &|| true)
        .unwrap()
        .unwrap();
    assert!(
        compiled_scene_with_settings_when(&doc, 0, 1.0, 0, &|| false)
            .unwrap()
            .is_none()
    );
    let cache = doc.scenes.lock().unwrap();
    assert_eq!(cache.image_settings, 9);
    assert!(Arc::ptr_eq(&cache.pages[&0].scene, &latest));
}

#[test]
fn nearest_and_bilinear_produce_distinct_image_pixels() {
    let page = Arc::new(PageScene {
        width: 16.0,
        height: 8.0,
        items: vec![Item::Image {
            width: 2,
            height: 1,
            rgba: vec![255, 0, 0, 255, 0, 0, 255, 255],
            matrix: [8.0, 0.0, 0.0, 8.0, 0.0, 0.0],
        }],
    });
    let cache = ImagePixmapCache::default();
    let nearest =
        kitab_pdf_scene::sampling::with_nearest(true, || render_page_bitmap(&page, 1.0, 0, &cache));
    let linear = kitab_pdf_scene::sampling::with_nearest(false, || {
        render_page_bitmap(&page, 1.0, 0, &cache)
    });
    let n = pixel(&nearest, 7, 4);
    let b = pixel(&linear, 7, 4);
    assert!(
        n[0] == 0 || n[2] == 0,
        "nearest preserves a source colour: {n:?}"
    );
    assert!(
        b[0] > 0 && b[2] > 0,
        "bilinear blends adjacent colours: {b:?}"
    );
    assert_ne!(nearest.bgra, linear.bgra);
}

#[test]
fn area_scan_tiles_match_whole_page_and_preserve_the_mean() {
    let mut rgba = Vec::new();
    for y in 0..64 {
        for x in 0..128 {
            let c = if (x + y) % 2 == 0 { 0 } else { 255 };
            rgba.extend_from_slice(&[c, c, c, 255]);
        }
    }
    let page = Arc::new(PageScene {
        width: 128.0,
        height: 64.0,
        items: vec![Item::Image {
            width: 128,
            height: 64,
            rgba,
            matrix: [1.0, 0.0, 0.0, 1.0, 0.0, 0.0],
        }],
    });
    let filtered = Arc::new(kitab_pdf_scene::sampling::area_scene(&page, 0.25));
    let cache = ImagePixmapCache::default();
    let whole = render_page_bitmap(&filtered, 0.25, 0, &cache);
    for (x, y, w, h) in [
        (0, 0, 7, 16),
        (7, 0, 11, 16),
        (18, 0, 14, 16),
        (3, 5, 19, 7),
    ] {
        let tile =
            render_tile_bitmap(&filtered, 0.25, 0, TilePx { x, y, w, h }, &cache, None).unwrap();
        for row in 0..h {
            for col in 0..w {
                assert_eq!(pixel(&tile, col, row), pixel(&whole, x + col, y + row));
                let colour = pixel(&tile, col, row);
                assert!((127..=129).contains(&colour[0]), "{colour:?}");
            }
        }
    }
}

#[test]
fn settings_change_cancels_a_request_waiting_on_scene_compilation() {
    let engine = PdfSceneEngine::new();
    let doc = fixture_doc();
    let old = engine.image_settings.load(Ordering::Acquire);
    let scenes = doc.scenes.lock().unwrap();
    let (send, entered) = std::sync::mpsc::channel();
    let send = Mutex::new(Some(send));
    let result = std::thread::scope(|scope| {
        let pending = scope.spawn(|| {
            compiled_scene_with_settings_when(&doc, 0, 1.0, old, &|| {
                if let Some(send) = send.lock().unwrap().take() {
                    send.send(()).unwrap();
                }
                engine.image_settings.load(Ordering::Acquire) == old
            })
        });
        let notified = entered
            .recv_timeout(std::time::Duration::from_secs(5))
            .is_ok();
        engine.set_image_render_settings(ImageRenderSettings {
            decode: ImageDecodeQuality::Full,
            scaling: ImageScaling::Area,
        });
        drop(scenes);
        let result = pending.join().unwrap();
        assert!(notified);
        result
    });
    assert!(result.unwrap().is_none());
    assert!(doc.scenes.lock().unwrap().pages.is_empty());
    let current = engine.image_settings.load(Ordering::Acquire);
    compiled_scene_with_settings_when(&doc, 0, 1.0, current, &|| true)
        .unwrap()
        .unwrap();
    assert_eq!(
        doc.scenes.lock().unwrap().pages[&0].info.detail,
        f32::INFINITY
    );
}

use super::*;
use kitab_core::TilePx;
use kitab_pdf_scene::kurbo::{Rect, Shape};
use kitab_pdf_scene::{Color, FillRule, Item, PageScene, Paint};

const RED: [u8; 4] = [0, 0, 255, 255];
const GREEN: [u8; 4] = [0, 255, 0, 255];
const BLUE: [u8; 4] = [255, 0, 0, 255];
const YELLOW: [u8; 4] = [0, 255, 255, 255];

fn four_colour_page() -> PageScene {
    let fill = |rect: Rect, rgba: [u8; 4]| Item::Fill {
        path: rect.to_path(0.1),
        paint: Paint::Solid(Color::from_rgba8(rgba[0], rgba[1], rgba[2], rgba[3])),
        rule: FillRule::NonZero,
    };
    PageScene {
        width: 80.0,
        height: 48.0,
        items: vec![
            fill(Rect::new(0.0, 0.0, 40.0, 24.0), [255, 0, 0, 255]),
            fill(Rect::new(40.0, 0.0, 80.0, 24.0), [0, 255, 0, 255]),
            fill(Rect::new(0.0, 24.0, 40.0, 48.0), [0, 0, 255, 255]),
            fill(Rect::new(40.0, 24.0, 80.0, 48.0), [255, 255, 0, 255]),
        ],
    }
}

fn pixel(bitmap: &Bitmap, x: u32, y: u32) -> [u8; 4] {
    let offset = ((y * bitmap.width + x) * 4) as usize;
    bitmap.bgra[offset..offset + 4].try_into().unwrap()
}

#[test]
fn quarter_turns_preserve_the_colours_and_swap_non_square_page_dimensions() {
    let page = Arc::new(four_colour_page());
    let cache = ImagePixmapCache::default();
    for (rotation, expected) in [
        (0, [RED, GREEN, BLUE, YELLOW]),
        (90, [BLUE, RED, YELLOW, GREEN]),
        (180, [YELLOW, BLUE, GREEN, RED]),
        (270, [GREEN, YELLOW, RED, BLUE]),
    ] {
        let bitmap = render_page_bitmap(&page, 1.25, rotation, &cache);
        let size = if rotation % 180 == 0 {
            (100, 60)
        } else {
            (60, 100)
        };
        assert_eq!((bitmap.width, bitmap.height), size, "rotation={rotation}");
        let centres = [
            (bitmap.width / 4, bitmap.height / 4),
            (bitmap.width * 3 / 4, bitmap.height / 4),
            (bitmap.width / 4, bitmap.height * 3 / 4),
            (bitmap.width * 3 / 4, bitmap.height * 3 / 4),
        ];
        for ((x, y), expected) in centres.into_iter().zip(expected) {
            assert_eq!(
                pixel(&bitmap, x, y),
                expected,
                "rotation={rotation} ({x},{y})"
            );
        }
    }
}

#[test]
fn rotated_tiles_return_exact_dimensions_and_match_the_rotated_page_at_their_offset() {
    let page = Arc::new(four_colour_page());
    let cache = ImagePixmapCache::default();
    for rotation in [0, 90, 180, 270] {
        let whole = render_page_bitmap(&page, 1.25, rotation, &cache);
        for (x, y) in [
            (5, 3),
            (whole.width - 19, 3),
            (5, whole.height - 13),
            (whole.width - 19, whole.height - 13),
        ] {
            let rect = TilePx { x, y, w: 11, h: 7 };
            let tile = render_tile_bitmap(&page, 1.25, rotation, rect, &cache, None).unwrap();
            assert_eq!((tile.width, tile.height), (rect.w, rect.h));
            assert_eq!(tile.bgra.len(), (rect.w * rect.h * 4) as usize);
            for row in 0..rect.h {
                for column in 0..rect.w {
                    assert_eq!(
                        pixel(&tile, column, row),
                        pixel(&whole, x + column, y + row),
                        "rotation={rotation} tile=({x},{y}) pixel=({column},{row})",
                    );
                }
            }
        }
    }
}

#[test]
fn whole_page_standins_bound_long_edges_without_allocating_a_long_page() {
    let page = Arc::new(PageScene {
        width: 100_000.0,
        height: 1.0,
        items: Vec::new(),
    });
    let cache = ImagePixmapCache::default();
    for (rotation, size) in [(0, (8192, 1)), (90, (1, 8192))] {
        let bitmap = render_page_bitmap(&page, 1.0, rotation, &cache);
        assert_eq!((bitmap.width, bitmap.height), size);
        assert_eq!(bitmap.bgra.len(), 8192 * 4);
        assert!(bitmap.bgra.iter().all(|channel| *channel == 255));
    }
    for (width, height, requested) in [
        (1.0, 100_000.0, 4.0),
        (100_000.0, 100_000.0, 1.0),
        (5000.0, 5000.0, 1.0),
        (595.0, 842.0, 1.0),
    ] {
        let (scale, pixels_w, pixels_h) = page_render_size(width, height, requested);
        assert!(scale <= requested);
        assert!(within_page_budget(f64::from(pixels_w), f64::from(pixels_h)));
        assert_eq!(pixels_w, (width * scale).round().max(1.0) as u16);
        assert_eq!(pixels_h, (height * scale).round().max(1.0) as u16);
    }
    assert!(!within_page_budget(8193.0, 1.0));
    assert!(!within_page_budget(5000.0, 5000.0));
    assert!(within_page_budget(512.0, 512.0));
}

#[test]
fn image_detail_uses_shared_tiers_without_a_preview_floor_or_deep_zoom_ceiling() {
    for (scale, expected) in [
        (0.0, 0.015625),
        (0.1, 0.125),
        (0.5, 0.5),
        (1.0, 1.0),
        (1.5, 2.0),
        (2.0, 2.0),
        (2.125, 4.0),
        (7.5, 8.0),
        (8.01, 16.0),
        (16.1, 32.0),
    ] {
        assert_eq!(scene_detail(scale), expected, "scale={scale}");
    }
}

fn fixture_doc() -> Arc<Doc> {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let path = [
        "../../../spike/kitab/tests/fixtures/pdf/01-text-outline.pdf",
        "../../../dist/fixtures/01-text-outline.pdf",
    ]
    .into_iter()
    .map(|relative| root.join(relative))
    .find(|path| path.is_file())
    .expect("01-text-outline.pdf is required");
    let engine = PdfSceneEngine::new();
    let (handle, _) = engine.open(&path, None).unwrap();
    engine.doc(handle).unwrap()
}

#[test]
fn concurrent_tiles_share_one_compiled_scene() {
    let doc = fixture_doc();
    let barrier = std::sync::Barrier::new(8);
    let scenes: Vec<_> = std::thread::scope(|scope| {
        let pending: Vec<_> = (0..8)
            .map(|_| {
                scope.spawn(|| {
                    barrier.wait();
                    compiled_scene(&doc, 0, 4.0).unwrap()
                })
            })
            .collect();
        pending
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect()
    });
    assert!(scenes.iter().all(|scene| Arc::ptr_eq(&scenes[0], scene)));
}

#[test]
fn preview_hits_preserve_upgraded_detail_and_keep_the_page_recently_used() {
    let doc = fixture_doc();
    let scene = Arc::new(four_colour_page());
    let info = SceneInfo {
        detail: 16.0,
        scaled_images: 1,
        image_bytes: 0,
        ..SceneInfo::default()
    };
    {
        let mut cache = doc.scenes.lock().unwrap();
        for page in 0..4 {
            cache.insert(page, scene.clone(), info);
        }
    }
    let preview = compiled_scene(&doc, 0, 0.5).unwrap();
    assert!(Arc::ptr_eq(&preview, &scene));
    let mut cache = doc.scenes.lock().unwrap();
    assert_eq!(cache.pages[&0].info.detail, 16.0);
    cache.insert(4, scene, info);
    assert!(
        cache.pages.contains_key(&0),
        "the reused page must survive LRU eviction"
    );
    assert!(
        !cache.pages.contains_key(&1),
        "the least recently used page should go"
    );
}

#[test]
fn a_two_page_spread_of_full_resolution_scans_stays_cached() {
    // A full-resolution scanned page is ~108 MB of RGBA and a preview ~27 MB.
    // Two visible pages used to evict each other every tile request (the 160 MB
    // budget held only one), so each recompiled the 4k scan at ~80 ms.
    const FULL: usize = 108 << 20;
    const PREVIEW: usize = 27 << 20;
    let doc = fixture_doc();
    let scene = Arc::new(four_colour_page());
    let full = SceneInfo {
        detail: 4.0,
        scaled_images: 0,
        image_bytes: FULL,
        ..SceneInfo::default()
    };
    let preview = SceneInfo {
        detail: 2.0,
        scaled_images: 1,
        image_bytes: PREVIEW,
        ..SceneInfo::default()
    };
    let mut cache = doc.scenes.lock().unwrap();
    for page in 1..=2 {
        cache.insert(page, scene.clone(), full);
    }
    cache.insert(3, scene.clone(), preview);
    assert!(cache.pages.contains_key(&1) && cache.pages.contains_key(&2));
    assert!(cache.pages.contains_key(&3));
    assert!(
        cache.image_bytes <= SCENE_CACHE_IMAGE_BYTES,
        "a spread plus a preview must fit"
    );
    // A third full-resolution scan still has to go, but never one of the two
    // pages already resident: the oldest is the only eviction candidate.
    cache.insert(4, scene, full);
    assert!(
        !cache.pages.contains_key(&1),
        "the least recently used scan should go first"
    );
    assert!(cache.pages.contains_key(&2) && cache.pages.contains_key(&3));
    assert!(cache.image_bytes <= SCENE_CACHE_IMAGE_BYTES);
}
