//! The engine seen exactly as `kitab-ui` sees it: through `DocEngine`.

use kitab_core::{RenderRequest, TilePx};
use kitab_engine_pdf::PdfSceneEngine;
use kitab_ui::engine::DocEngine;
use std::path::Path;

fn fixture() -> Option<std::path::PathBuf> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../spike/kitab/tests/fixtures/pdf/01-text-outline.pdf");
    if path.is_file() { Some(path) } else { None }
}

fn dark_pixels(bitmap: &kitab_core::Bitmap) -> usize {
    // BGRA, premultiplied, on white paper: a dark pixel has all three channels low.
    bitmap
        .bgra
        .chunks_exact(4)
        .filter(|pixel| pixel[0] < 160 && pixel[2] < 160)
        .count()
}

#[test]
fn opens_and_reports_page_sizes() {
    let Some(path) = fixture() else { return };
    let engine = PdfSceneEngine::new();
    let (handle, info) = engine.open(&path, None).unwrap();
    assert_eq!(info.format, kitab_core::Format::Pdf);
    assert_eq!(info.page_count, 40);
    assert_eq!(info.page_sizes.len(), 40);
    let first = info.page_sizes[0];
    assert!(
        (first.w - 595.0).abs() < 1.0 && (first.h - 842.0).abs() < 1.0,
        "{first:?}"
    );
    engine.close(handle);
}

#[test]
fn renders_a_page_and_a_tile() {
    let Some(path) = fixture() else { return };
    let engine = PdfSceneEngine::new();
    let (handle, _info) = engine.open(&path, None).unwrap();
    let page = engine
        .render(
            handle,
            RenderRequest {
                page: 0,
                scale: 1.0,
                rotation: 0,
                tile: None,
                generation: 0,
            },
        )
        .unwrap()
        .expect("page renders");
    // The page is 595x842 pt; vello rounds the raster size, so accept the exact size.
    assert_eq!((page.width, page.height), (595, 842));
    assert_eq!(page.bgra.len() as u32, page.width * page.height * 4);
    assert!(dark_pixels(&page) > 1000, "page looks blank");

    let tile = engine
        .render(
            handle,
            RenderRequest {
                page: 0,
                scale: 1.0,
                rotation: 0,
                tile: Some(TilePx {
                    x: 0,
                    y: 0,
                    w: 256,
                    h: 256,
                }),
                generation: 0,
            },
        )
        .unwrap()
        .expect("tile renders");
    assert_eq!((tile.width, tile.height), (256, 256));
    // The tile must be the top-left corner of the page, pixel for pixel.
    let mut mismatches = 0;
    for row in 0..256usize {
        for column in 0..256usize {
            let a = (row * page.width as usize + column) * 4;
            let b = (row * 256 + column) * 4;
            if (page.bgra[a] as i32 - tile.bgra[b] as i32).abs() > 2 {
                mismatches += 1;
            }
        }
    }
    assert_eq!(mismatches, 0, "tile disagrees with the page corner");
    engine.close(handle);
}

#[test]
fn drops_stale_generations() {
    let Some(path) = fixture() else { return };
    let engine = PdfSceneEngine::new();
    let (handle, _info) = engine.open(&path, None).unwrap();
    engine.set_generation(handle, 7);
    let stale = engine
        .render(
            handle,
            RenderRequest {
                page: 0,
                scale: 1.0,
                rotation: 0,
                tile: None,
                generation: 6,
            },
        )
        .unwrap();
    assert!(stale.is_none(), "stale request should be dropped");
    let fresh = engine
        .render(
            handle,
            RenderRequest {
                page: 0,
                scale: 1.0,
                rotation: 0,
                tile: None,
                generation: 7,
            },
        )
        .unwrap();
    assert!(fresh.is_some());
    engine.close(handle);
}

#[test]
fn tiles_are_exact_at_high_zoom() {
    let Some(path) = fixture() else { return };
    let engine = PdfSceneEngine::new();
    let (handle, _info) = engine.open(&path, None).unwrap();
    // 4x zoom: the tile path is what a deep-zoom viewer uses.
    for tile in [
        TilePx {
            x: 0,
            y: 0,
            w: 512,
            h: 512,
        },
        TilePx {
            x: 1024,
            y: 512,
            w: 512,
            h: 512,
        },
        TilePx {
            x: 2000,
            y: 3000,
            w: 64,
            h: 64,
        },
    ] {
        let rendered = engine
            .render(
                handle,
                RenderRequest {
                    page: 0,
                    scale: 4.0,
                    rotation: 0,
                    tile: Some(tile),
                    generation: 0,
                },
            )
            .unwrap()
            .expect("tile renders");
        assert_eq!(
            (rendered.width, rendered.height),
            (tile.w, tile.h),
            "tile {tile:?}"
        );
        assert_eq!(rendered.bgra.len() as u32, tile.w * tile.h * 4);
    }
    engine.close(handle);
}
#[test]
fn tile_offsets_match_the_page_at_high_zoom() {
    let Some(path) = fixture() else { return };
    let engine = PdfSceneEngine::new();
    let (handle, _info) = engine.open(&path, None).unwrap();
    let scale = 4.0;
    let page = engine
        .render(
            handle,
            RenderRequest {
                page: 0,
                scale,
                rotation: 0,
                tile: None,
                generation: 0,
            },
        )
        .unwrap()
        .expect("page renders");
    let tile = TilePx {
        x: 1024,
        y: 512,
        w: 512,
        h: 512,
    };
    let rendered = engine
        .render(
            handle,
            RenderRequest {
                page: 0,
                scale,
                rotation: 0,
                tile: Some(tile),
                generation: 0,
            },
        )
        .unwrap()
        .expect("tile renders");

    let mut mismatches = 0;
    for row in (0..512usize).step_by(7) {
        for column in (0..512usize).step_by(7) {
            let a =
                ((tile.y as usize + row) * page.width as usize + (tile.x as usize + column)) * 4;
            let b = (row * 512 + column) * 4;
            if a + 3 < page.bgra.len() && (page.bgra[a] as i32 - rendered.bgra[b] as i32).abs() > 2
            {
                mismatches += 1;
            }
        }
    }
    assert_eq!(
        mismatches, 0,
        "tile at ({}, {}) is offset from the page",
        tile.x, tile.y
    );
    engine.close(handle);
}
