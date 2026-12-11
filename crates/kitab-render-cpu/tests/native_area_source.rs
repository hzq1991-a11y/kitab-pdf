//! Area preparation must preserve render bytes and source image-cache identity.
use kitab_pdf_scene::kurbo::{Affine, Rect, Shape};
use kitab_pdf_scene::{Color, FillRule, Item, MaskKind, MaskScene, PageScene, Paint, sampling};
use kitab_render_cpu::{
    image_cache::ImagePixmapCache,
    native::{self, SceneOptions},
};
use std::sync::Arc;

fn image(seed: u8, matrix: [f32; 6]) -> Item {
    Item::Image {
        width: 4,
        height: 4,
        rgba: (0..16u8)
            .flat_map(|i| [seed.wrapping_add(i * 7), i * 11, i * 13, i * 15])
            .collect(),
        matrix,
    }
}

fn scene() -> Arc<PageScene> {
    let Item::Image {
        width,
        height,
        rgba,
        matrix,
    } = image(91, [4., 0., 0., 5., 5., 5.])
    else {
        unreachable!()
    };
    Arc::new(PageScene {
        width: 48.,
        height: 48.,
        items: vec![
            image(7, [5., 0., 0., 5., 1., 1.]),
            Item::Fill {
                path: Rect::new(5., 5., 24., 25.).to_path(0.1),
                paint: Paint::Image {
                    width,
                    height,
                    rgba,
                    matrix,
                },
                rule: FillRule::NonZero,
            },
            Item::PushMask(Box::new(MaskScene {
                kind: MaskKind::Alpha,
                background: None,
                transfer: None,
                items: vec![image(33, [5., 0., 0., 5., 24., 22.])],
            })),
            Item::Fill {
                path: Rect::new(22., 20., 46., 46.).to_path(0.1),
                paint: Paint::Solid(Color::from_rgba8(40, 80, 180, 190)),
                rule: FillRule::NonZero,
            },
            Item::PopMask,
        ],
    })
}

#[test]
fn shared_noop_area_preserves_render_bytes_and_reuses_all_image_pixmaps() {
    let source = scene();
    let prepared = sampling::area_scene_shared_with_check(&source, 1.0, &|| true).unwrap();
    assert!(Arc::ptr_eq(&prepared, &source));
    let legacy = sampling::area_scene(&source, 1.0);
    assert_eq!(*prepared, legacy);
    let cache = ImagePixmapCache::default();
    let options = SceneOptions {
        scale: 1.,
        white_background: true,
    };
    let mut expected = vec![0; 48 * 48 * 4];
    native::render_into(&legacy, &options, &mut expected);
    for _ in 0..2 {
        let mut actual = vec![0; expected.len()];
        native::render_into_cached(&prepared, &options, &mut actual, &cache);
        assert_eq!(actual, expected);
    }
    assert_eq!(
        cache.stats().misses,
        3,
        "ordinary, fill-paint, and mask images each convert once"
    );
    assert_eq!(cache.stats().hits, 3);
}

#[test]
fn mixed_area_still_filters_and_matches_page_and_new_tile_pixels() {
    let mut source = scene();
    Arc::get_mut(&mut source)
        .unwrap()
        .items
        .push(image(123, [0.5, 0., 0., 0.5, 30., 1.]));
    let prepared = sampling::area_scene_shared_with_check(&source, 1., &|| true).unwrap();
    assert!(!Arc::ptr_eq(&prepared, &source));
    let legacy = sampling::area_scene(&source, 1.);
    assert_eq!(*prepared, legacy);
    let cache = ImagePixmapCache::default();
    let options = SceneOptions {
        scale: 1.,
        white_background: true,
    };
    for (x, y) in [(0., 0.), (8., 4.), (24., 20.)] {
        let transform = Affine::translate((-x, -y));
        let expected = native::render_with_transform(&legacy, &options, 24, 24, transform);
        let actual = native::render_with_transform_cached(
            &prepared,
            &options,
            24,
            24,
            transform,
            Some(&cache),
        );
        assert_eq!(actual.data_as_u8_slice(), expected.data_as_u8_slice());
    }
}
