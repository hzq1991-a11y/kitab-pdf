//! The premultiplied-image cache must not change pixels, even when several threads
//! render the same scene or two scenes carry identical image bytes.
use kitab_pdf_scene::{FillRule, Item, MaskKind, MaskScene, PageScene, Paint};
use kitab_render_cpu::image_cache::ImagePixmapCache;
use kitab_render_cpu::native::{
    SceneOptions, render_into, render_into_cached, render_with_transform,
    render_with_transform_cached,
};
use std::sync::Arc;
use vello_cpu::kurbo::{Affine, Rect, Shape};

fn pixels(seed: u8) -> Vec<u8> {
    (0..16)
        .flat_map(|i| {
            [
                seed.wrapping_add(i * 13),
                seed.wrapping_add(i * 29),
                seed.wrapping_add(i * 47),
                40 + (i * 11) % 200,
            ]
        })
        .collect()
}

fn image_item(seed: u8, matrix: [f32; 6]) -> Item {
    Item::Image {
        width: 4,
        height: 4,
        rgba: pixels(seed),
        matrix,
    }
}

fn scene() -> Arc<PageScene> {
    Arc::new(PageScene {
        width: 96.0,
        height: 72.0,
        items: vec![
            image_item(7, [8.0, 0.0, 0.0, 8.0, 5.0, 5.0]),
            Item::Fill {
                path: Rect::new(2.0, 44.0, 30.0, 68.0).to_path(0.1),
                paint: Paint::Image {
                    width: 4,
                    height: 4,
                    rgba: pixels(91),
                    matrix: [7.0, 0.0, 0.0, 6.0, 2.0, 44.0],
                },
                rule: FillRule::NonZero,
            },
            Item::PushMask(Box::new(MaskScene {
                background: None,
                transfer: None,
                kind: MaskKind::Alpha,
                items: vec![image_item(33, [10.0, 0.0, 0.0, 10.0, 40.0, 20.0])],
            })),
            Item::Fill {
                path: Rect::new(36.0, 8.0, 92.0, 66.0).to_path(0.1),
                paint: Paint::Solid(kitab_pdf_scene::Color::from_rgba8(30, 90, 210, 190)),
                rule: FillRule::NonZero,
            },
            Item::PopMask,
        ],
    })
}

fn options() -> SceneOptions {
    SceneOptions {
        scale: 1.0,
        white_background: true,
    }
}

#[test]
fn cached_render_matches_uncached_page_pixels() {
    let scene = scene();
    let cache = ImagePixmapCache::default();
    let mut cached = vec![0u8; 96 * 72 * 4];
    render_into_cached(&scene, &options(), &mut cached, &cache);

    let mut plain = vec![0u8; 96 * 72 * 4];
    render_into(&scene, &options(), &mut plain);
    assert_eq!(cached, plain);

    let mut again = vec![0u8; 96 * 72 * 4];
    render_into_cached(&scene, &options(), &mut again, &cache);
    assert_eq!(again, plain);
    let stats = cache.stats();
    assert!(
        stats.hits >= 3,
        "expected the page and mask images to hit: {stats:?}"
    );
    assert!(stats.bytes > 0);
}

#[test]
fn cached_tile_matches_uncached_tile_pixels() {
    let scene = scene();
    let cache = ImagePixmapCache::default();
    let base = Affine::scale(1.0) * Affine::translate((-32.0, -16.0));
    let cached = render_with_transform_cached(&scene, &options(), 64, 56, base, Some(&cache));
    let plain = render_with_transform(&scene, &options(), 64, 56, base);
    assert_eq!(
        cached.data_as_u8_slice(),
        plain.data_as_u8_slice(),
        "tile pixels must be identical with the cache"
    );
}

#[test]
fn concurrent_cached_renders_keep_independent_pixels() {
    let scene = scene();
    let cache = Arc::new(ImagePixmapCache::default());
    let mut expected = vec![0u8; 96 * 72 * 4];
    render_into(&scene, &options(), &mut expected);
    let expected = Arc::new(expected);

    std::thread::scope(|scope| {
        for _ in 0..8 {
            let scene = Arc::clone(&scene);
            let cache = Arc::clone(&cache);
            let expected = Arc::clone(&expected);
            scope.spawn(move || {
                let mut buffer = vec![0u8; 96 * 72 * 4];
                render_into_cached(&scene, &options(), &mut buffer, &cache);
                assert_eq!(buffer, *expected);
            });
        }
    });
    let stats = cache.stats();
    assert!(
        stats.hits >= 7,
        "one prepared image should serve every thread: {stats:?}"
    );
    assert_eq!(
        stats.misses, 3,
        "page image, fill-paint image and mask image"
    );
}

#[test]
fn identical_bytes_in_distinct_scenes_do_not_share_entries() {
    let cache = ImagePixmapCache::default();
    let first = scene();
    let second = scene();
    let mut a = vec![0u8; 96 * 72 * 4];
    let mut b = vec![0u8; 96 * 72 * 4];
    render_into_cached(&first, &options(), &mut a, &cache);
    render_into_cached(&second, &options(), &mut b, &cache);
    assert_eq!(a, b);
    assert_eq!(cache.stats().misses, 6, "no hit may cross scene identity");
    assert_eq!(cache.stats().hits, 0);
}
