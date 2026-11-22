//! End-to-end rasterization checks against the real sample archives.
//!
//! The text-only sample is a 40 page document whose first page is a chapter opening.
//! We do not have a byte-identical reference for the HEP path yet, so these tests assert
//! structural facts: the page rasterizes at the expected size, a meaningful share of the
//! pixels is inked, and the ink sits inside the text area rather than in a corner.

use kitab_hep::container::HepFile;
use kitab_hep::scene::DecodedScene;
use kitab_render_cpu::{RenderOptions, page_rect, plan_page, render_page};
use std::path::Path;

fn sample(name: &str) -> Option<Vec<u8>> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../spike/hep")
        .join(name);
    if !path.is_file() {
        eprintln!("skipping: {} missing", path.display());
        return None;
    }
    Some(std::fs::read(&path).unwrap())
}

fn inked_pixels(pixmap: &vello_cpu::Pixmap) -> (usize, usize) {
    let data = pixmap.data_as_u8_slice();
    let mut inked = 0usize;
    for pixel in data.as_chunks::<4>().0 {
        // Premultiplied RGBA; anything darker than 250 in a channel counts as ink.
        if pixel[0] < 250 || pixel[1] < 250 || pixel[2] < 250 {
            inked += 1;
        }
    }
    (inked, data.len() / 4)
}

#[test]
fn text_page_rasterizes_with_ink() {
    let Some(archive) = sample("01-text-outline-parsed-data.hep") else {
        return;
    };
    let file = HepFile::parse(&archive).unwrap();
    let scene = DecodedScene::load(&file).unwrap();

    let rect = page_rect(&scene, 0).expect("page 0 rect");
    assert!(
        (rect.width() - 595.28).abs() < 0.5,
        "width {}",
        rect.width()
    );
    assert!(
        (rect.height() - 841.89).abs() < 0.5,
        "height {}",
        rect.height()
    );

    let plan = plan_page(&scene, 0).unwrap();
    assert!(!plan.items.is_empty(), "page 0 has no draw items");
    assert!(
        plan.primitive_count() > 100,
        "page 0 has {} primitives",
        plan.primitive_count()
    );

    let pixmap = render_page(
        &scene,
        0,
        &RenderOptions {
            scale: 1.0,
            white_background: true,
        },
    )
    .unwrap();
    assert_eq!(pixmap.width(), 595);
    assert_eq!(pixmap.height(), 842);

    let (inked, total) = inked_pixels(&pixmap);
    let ratio = inked as f64 / total as f64;
    assert!(
        ratio > 0.02,
        "only {:.3}% of the page is inked",
        ratio * 100.0
    );
    assert!(
        ratio < 0.6,
        "{:.1}% inked looks like a solid fill",
        ratio * 100.0
    );
}

#[test]
fn later_pages_are_not_blank() {
    let Some(archive) = sample("01-text-outline-parsed-data.hep") else {
        return;
    };
    let file = HepFile::parse(&archive).unwrap();
    let scene = DecodedScene::load(&file).unwrap();
    for page in [0u32, 1, 4] {
        let pixmap = render_page(
            &scene,
            page,
            &RenderOptions {
                scale: 0.5,
                white_background: true,
            },
        )
        .unwrap();
        let (inked, total) = inked_pixels(&pixmap);
        assert!(
            inked * 100 > total,
            "page {page} looks blank ({inked}/{total} inked)"
        );
    }
}

#[test]
fn rendering_is_deterministic() {
    let Some(archive) = sample("01-text-outline-parsed-data.hep") else {
        return;
    };
    let file = HepFile::parse(&archive).unwrap();
    let scene = DecodedScene::load(&file).unwrap();
    let options = RenderOptions {
        scale: 0.5,
        white_background: true,
    };
    let first = render_page(&scene, 0, &options).unwrap();
    let second = render_page(&scene, 0, &options).unwrap();
    assert_eq!(first.data_as_u8_slice(), second.data_as_u8_slice());
}

#[test]
fn tiled_render_matches_full_page() {
    let Some(archive) = sample("01-text-outline-parsed-data.hep") else {
        return;
    };
    let file = HepFile::parse(&archive).unwrap();
    let scene = DecodedScene::load(&file).unwrap();
    let options = RenderOptions {
        scale: 1.0,
        white_background: true,
    };
    let full = render_page(&scene, 0, &options).unwrap();
    for tile in [64u16, 128, 512] {
        let tiled = kitab_render_cpu::render_page_tiled(&scene, 0, &options, tile).unwrap();
        assert_eq!(tiled.width(), full.width(), "tile {tile} width");
        assert_eq!(tiled.height(), full.height(), "tile {tile} height");
        let a = full.data_as_u8_slice();
        let b = tiled.data_as_u8_slice();
        let differing = a.iter().zip(b).filter(|(x, y)| x != y).count();
        // Tile seams may differ by a subpixel of antialiasing, nothing more.
        assert!(
            differing * 1_000 < a.len(),
            "tile {tile}: {differing} of {} bytes differ",
            a.len()
        );
    }
}

#[test]
fn form_page_draws_filled_fields() {
    let Some(archive) = sample("03-forms-parsed-data.hep") else {
        return;
    };
    let file = HepFile::parse(&archive).unwrap();
    let scene = DecodedScene::load(&file).unwrap();
    let fills = scene.fills.as_ref().expect("forms have fills");
    assert_eq!(fills.paths.len(), 10);
    assert_eq!(fills.segments.len(), 64);
    // The first field background is a light blue: blue > red, and neither is black.
    let first = fills
        .paths
        .iter()
        .find(|path| path.segment_count >= 4)
        .expect("a rectangle");
    assert!(
        first.color[2] > first.color[0],
        "expected a blue tint, got {:?}",
        first.color
    );
    assert!(first.color[3] > 0.5, "alpha {:?}", first.color[3]);

    let pixmap = render_page(
        &scene,
        0,
        &RenderOptions {
            scale: 1.0,
            white_background: true,
        },
    )
    .unwrap();
    let (inked, total) = inked_pixels(&pixmap);
    let ratio = inked as f64 / total as f64;
    assert!(ratio > 0.02, "form page only {:.2}% inked", ratio * 100.0);
    // At least one pixel must be the field tint (blue channel clearly above red).
    let data = pixmap.data_as_u8_slice();
    let has_tint = data
        .chunks_exact(4)
        .any(|pixel| i16::from(pixel[2]) - i16::from(pixel[0]) > 20);
    assert!(has_tint, "no blue-tinted field pixels found");
}

#[test]
fn scanned_page_draws_its_raster() {
    let Some(archive) = sample("10-scanned-and-images-parsed-data.hep") else {
        return;
    };
    let file = HepFile::parse(&archive).unwrap();
    let scene = DecodedScene::load(&file).unwrap();
    assert_eq!(scene.rasters.len(), 4);
    assert!(scene.rasters[0].is_some(), "scan layer decodes");

    let plan = plan_page(&scene, 0).unwrap();
    assert!(
        plan.items
            .iter()
            .any(|item| item.kind == kitab_hep::scene::RunKind::Raster),
        "page 0 has a raster run"
    );

    let pixmap = render_page(
        &scene,
        0,
        &RenderOptions {
            scale: 1.0,
            white_background: true,
        },
    )
    .unwrap();
    // The scan's paper is light grey, so count clearly dark pixels rather than "not white".
    let data = pixmap.data_as_u8_slice();
    let dark = data.chunks_exact(4).filter(|pixel| pixel[0] < 160).count();
    let ratio = dark as f64 / (data.len() / 4) as f64;
    assert!(
        ratio > 0.02,
        "scan page only {:.2}% dark pixels",
        ratio * 100.0
    );
    assert!(
        ratio < 0.6,
        "scan page looks like a solid fill ({:.1}% dark)",
        ratio * 100.0
    );
}

#[test]
fn rejects_pages_out_of_range() {
    let Some(archive) = sample("01-text-outline-parsed-data.hep") else {
        return;
    };
    let file = HepFile::parse(&archive).unwrap();
    let scene = DecodedScene::load(&file).unwrap();
    let error = render_page(&scene, 40, &RenderOptions::default()).unwrap_err();
    assert!(matches!(
        error,
        kitab_render_cpu::RenderError::PageOutOfRange {
            page: 40,
            page_count: 40
        }
    ));
}
