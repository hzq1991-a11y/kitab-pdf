//! Deep-zoom CPU geometry, detail upgrades, and shared scene compilation.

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
    let page = four_colour_page();
    for (rotation, expected) in [
        (0, [RED, GREEN, BLUE, YELLOW]),
        (90, [BLUE, RED, YELLOW, GREEN]),
        (180, [YELLOW, BLUE, GREEN, RED]),
        (270, [GREEN, YELLOW, RED, BLUE]),
    ] {
        let bitmap = render_page_bitmap(&page, 1.25, rotation);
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
    let page = four_colour_page();
    for rotation in [0, 90, 180, 270] {
        let whole = render_page_bitmap(&page, 1.25, rotation);
        for (x, y) in [
            (5, 3),
            (whole.width - 19, 3),
            (5, whole.height - 13),
            (whole.width - 19, whole.height - 13),
        ] {
            let rect = TilePx { x, y, w: 11, h: 7 };
            let tile = render_tile_bitmap(&page, 1.25, rotation, rect).unwrap();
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
    let page = PageScene {
        width: 100_000.0,
        height: 1.0,
        items: Vec::new(),
    };
    for (rotation, size) in [(0, (8192, 1)), (90, (1, 8192))] {
        let bitmap = render_page_bitmap(&page, 1.0, rotation);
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
