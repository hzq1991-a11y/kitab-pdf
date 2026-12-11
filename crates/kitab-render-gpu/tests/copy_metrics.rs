//! Validate the measurement boundary, including work preceding a failed scene.
#![cfg(feature = "copy-metrics")]
use kitab_pdf_scene::{FillRule, Item, PageScene, Paint};
use kitab_render_gpu::{copy_metrics::capture, scene};
use vello::kurbo::{Affine, Rect, Shape};

fn image(width: u32, height: u32) -> Item {
    Item::Image {
        width,
        height,
        rgba: vec![255; width as usize * height as usize * 4],
        matrix: [1., 0., 0., 1., 0., 0.],
    }
}
fn page(items: Vec<Item>) -> PageScene {
    PageScene {
        width: 100.,
        height: 100.,
        items,
    }
}

#[test]
fn full_crop_and_disabled_capture_have_distinct_counts() {
    let page = page(vec![image(100, 100)]);
    let (result, s) = capture(true, || scene::to_vello(&page, 1.));
    assert!(result.is_ok());
    assert_eq!((s.full_count, s.full_bytes, s.crop_count), (1, 40_000, 0));
    let (result, s) = capture(true, || {
        scene::to_vello_tile(&page, Affine::IDENTITY, Rect::new(10., 10., 20., 20.))
    });
    assert!(result.is_ok());
    assert_eq!(
        (s.full_count, s.crop_count, s.crop_bytes, s.crop_whole_count),
        (0, 1, 12 * 12 * 4, 0)
    );
    let (_, s) = capture(true, || {
        scene::to_vello_tile(&page, Affine::IDENTITY, Rect::new(0., 0., 100., 100.))
    });
    assert_eq!((s.crop_bytes, s.crop_whole_count), (40_000, 1));
    let (result, s) = capture(false, || scene::to_vello(&page, 1.));
    assert!(result.is_ok());
    assert_eq!(
        (
            s.full_count,
            s.full_bytes,
            s.full_ns,
            s.crop_count,
            s.size_rejects
        ),
        (0, 0, 0, 0, 0)
    );
}

#[test]
fn a_tile_image_paint_keeps_the_full_resource() {
    let page = page(vec![Item::Fill {
        path: Rect::new(0., 0., 100., 100.).to_path(0.1),
        rule: FillRule::NonZero,
        paint: Paint::Image {
            width: 100,
            height: 100,
            rgba: vec![255; 40_000],
            matrix: [1., 0., 0., 1., 0., 0.],
        },
    }]);
    let (result, s) = capture(true, || {
        scene::to_vello_tile(&page, Affine::IDENTITY, Rect::new(10., 10., 20., 20.))
    });
    assert!(result.is_ok());
    assert_eq!((s.full_count, s.full_bytes, s.crop_count), (1, 40_000, 0));
}

#[test]
fn rejection_retains_prior_copies_and_empty_crop_copies_nothing() {
    let page = page(vec![image(2, 2), image(8193, 1)]);
    let (result, s) = capture(true, || scene::to_vello(&page, 1.));
    assert!(matches!(result, Err(scene::Unsupported::ImageAtlas)));
    assert_eq!((s.full_count, s.full_bytes, s.size_rejects), (1, 16, 1));
    let (result, s) = capture(true, || {
        scene::to_vello_tile(
            &page,
            Affine::IDENTITY,
            Rect::new(9000., 9000., 9010., 9010.),
        )
    });
    assert!(result.is_ok());
    assert_eq!((s.full_count, s.crop_count, s.size_rejects), (0, 0, 0));
}
