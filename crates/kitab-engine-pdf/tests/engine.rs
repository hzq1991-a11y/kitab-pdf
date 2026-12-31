//! The engine seen exactly as `kitab-ui` sees it: through `DocEngine`.

use kitab_core::{RenderRequest, TilePx};
use kitab_engine_mupdf::MupdfEngine;
use kitab_engine_pdf::{PdfSceneEngine, RoutingEngine};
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
fn routed_labels_selection_and_find_agree() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../cpdfmanual.pdf");
    if !path.is_file() {
        return;
    }
    let engine = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
    let (doc, info) = engine.open(&path, None).unwrap();
    let labels = info.page_labels.as_ref().unwrap();
    assert_eq!(labels.len(), info.page_count as usize);
    assert_eq!(labels[0], "i");
    assert_eq!(&labels[16..20], ["xvii", "xviii", "1", "2"]);
    assert_eq!(
        engine
            .relayout(doc, Default::default())
            .unwrap()
            .page_labels,
        info.page_labels
    );
    let chars = engine.page_chars(doc, 2);
    let copied = chars
        .chunk_by(|a, b| a.line == b.line)
        .map(|s| s.iter().map(|c| c.ch).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    assert_eq!(copied, engine.page_text(doc, 2).unwrap());
    assert!(
        copied
            .contains("Read in.pdf, select pages 1, 2, 3 and 6, and write those pages to out.pdf.")
    );
    let hits = engine.find_page(doc, 2, "merge", Default::default());
    let commands: Vec<_> = hits
        .iter()
        .filter(|h| h.context.starts_with("cpdf -merge in.pdf in2.pdf"))
        .collect();
    assert_eq!(commands.len(), 2, "{hits:?}");
    let matched = chars
        .windows(5)
        .find(|s| s.iter().map(|c| c.ch).eq("merge".chars()))
        .unwrap();
    assert_eq!(
        commands[0].quads,
        matched.iter().map(|c| c.rect).collect::<Vec<_>>()
    );
    assert!(
        engine
            .find_page(doc, 2, "me rge", Default::default())
            .is_empty()
    );
    assert_eq!(
        engine
            .find_page(doc, 2, "-merge in.pdf", Default::default())
            .len(),
        2
    );
    engine.close(doc);
}

#[test]
fn embedded_cid_text_is_selectable_and_searchable() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../lshort-zh-cn.pdf");
    if !path.is_file() {
        return;
    }
    let engine = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
    let (doc, _) = engine.open(&path, None).unwrap();
    let chars = engine.page_chars(doc, 2);
    assert!(
        chars
            .iter()
            .map(|c| c.ch)
            .collect::<String>()
            .contains("参与此次修订的朋友包括：")
    );
    let hits = engine.find_page(doc, 2, "中文版致谢", Default::default());
    assert!(hits.len() >= 2);
    assert!(
        hits.iter()
            .all(|h| h.quads.len() == 5 && h.quads.iter().all(|q| q.w > 0.0 && q.h > 0.0))
    );
    engine.close(doc);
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
fn routed_outline_matches_the_original_reader() {
    let Some(path) = fixture() else { return };
    // The router supplements the PDF engine's empty outline from MuPDF metadata,
    // while pages are still drawn by the PDF engine (D35).
    let routed = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
    let original = MupdfEngine::new(1);
    let (handle, info) = routed.open(&path, None).unwrap();
    let (original_handle, original_info) = original.open(&path, None).unwrap();
    assert_eq!(info.page_count, original_info.page_count);
    assert_eq!(
        info.outline, original_info.outline,
        "outline matches the original reader"
    );
    assert_eq!(info.outline.len(), 8, "8 chapters");
    let total: usize = info
        .outline
        .iter()
        .map(|chapter| 1 + chapter.children.len())
        .sum();
    assert_eq!(total, 24, "8 chapters, 2 sections each");
    for chapter in &info.outline {
        assert!(chapter.page.is_some(), "chapters have page targets");
        assert!(!chapter.children.is_empty(), "chapters have sections");
    }
    routed.close(handle);
    original.close(original_handle);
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

/// A fallback engine that paints a 4x4 marker, so a test can tell who rendered a page.
#[derive(Default, Clone)]
struct MarkerEngine {
    opened: std::sync::Arc<std::sync::Mutex<Vec<std::path::PathBuf>>>,
    rendered: std::sync::Arc<std::sync::Mutex<Vec<u32>>>,
    rendering: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl DocEngine for MarkerEngine {
    fn open(
        &self,
        path: &std::path::Path,
        _password: Option<&str>,
    ) -> Result<(kitab_ui::DocHandle, kitab_core::DocInfo), kitab_core::OpenError> {
        self.opened.lock().unwrap().push(path.to_path_buf());
        Ok((
            900,
            kitab_core::DocInfo {
                format: kitab_core::Format::Pdf,
                title: None,
                author: None,
                page_count: 1,
                page_sizes: vec![kitab_core::SizePt { w: 10.0, h: 10.0 }],
                outline: Vec::new(),
                permissions: kitab_core::Permissions::default(),
                encryption: None,
                repaired: true,
                reflowable: false,
                right_to_left: false,
                page_labels: None,
            },
        ))
    }

    fn render(
        &self,
        _doc: kitab_ui::DocHandle,
        req: kitab_core::RenderRequest,
    ) -> Result<Option<kitab_core::Bitmap>, String> {
        self.rendered.lock().unwrap().push(req.page);
        Ok(Some(kitab_core::Bitmap {
            width: 4,
            height: 4,
            bgra: vec![10, 20, 30, 255].repeat(16),
        }))
    }

    fn set_generation(&self, _doc: kitab_ui::DocHandle, _generation: u64) {}

    fn links(&self, _doc: kitab_ui::DocHandle, _page: u32) -> Vec<kitab_core::Link> {
        Vec::new()
    }

    fn find(
        &self,
        _doc: kitab_ui::DocHandle,
        _query: &str,
        _options: kitab_core::FindOptions,
        _on_hit: &mut dyn FnMut(kitab_core::FindHit) -> bool,
    ) {
    }

    fn find_page(
        &self,
        _doc: kitab_ui::DocHandle,
        _page: u32,
        _query: &str,
        _options: kitab_core::FindOptions,
    ) -> Vec<kitab_core::FindHit> {
        Vec::new()
    }

    fn page_chars(&self, _doc: kitab_ui::DocHandle, _page: u32) -> Vec<kitab_core::TextChar> {
        Vec::new()
    }

    fn page_text(&self, _doc: kitab_ui::DocHandle, _page: u32) -> Option<String> {
        None
    }

    fn extract_pages(
        &self,
        _src: &std::path::Path,
        _password: Option<&str>,
        _pages: &[u32],
        _out: &std::path::Path,
    ) -> Result<(), String> {
        Ok(())
    }

    fn merge(
        &self,
        _inputs: &[(std::path::PathBuf, Option<String>)],
        _out: &std::path::Path,
    ) -> Result<u32, String> {
        Ok(0)
    }

    fn rendering(&self) -> bool {
        self.rendering.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn close(&self, _doc: kitab_ui::DocHandle) {}
}

#[test]
fn router_reports_fallback_render_activity() {
    let marker = MarkerEngine::default();
    let engine = kitab_engine_pdf::RoutingEngine::new(PdfSceneEngine::new(), marker.clone());
    assert!(!engine.rendering());
    marker
        .rendering
        .store(true, std::sync::atomic::Ordering::Relaxed);
    assert!(engine.rendering());
    marker
        .rendering
        .store(false, std::sync::atomic::Ordering::Relaxed);
    assert!(!engine.rendering());
}

fn fixture_named(name: &str) -> Option<std::path::PathBuf> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../../spike/kitab/tests/fixtures/pdf")
        .join(name);
    if path.is_file() { Some(path) } else { None }
}

fn render_page(
    engine: &kitab_engine_pdf::RoutingEngine<MarkerEngine>,
    handle: kitab_ui::DocHandle,
) -> kitab_core::Bitmap {
    engine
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
        .expect("a page renders")
}

#[test]
fn annotated_pages_go_to_the_fallback_engine() {
    let Some(path) = fixture_named("03-forms.pdf") else {
        return;
    };
    let marker = MarkerEngine::default();
    let engine = kitab_engine_pdf::RoutingEngine::new(PdfSceneEngine::new(), marker.clone());
    let (handle, info) = engine.open(&path, None).unwrap();
    assert_eq!(info.page_count, 1);

    let bitmap = render_page(&engine, handle);
    assert_eq!(
        (bitmap.width, bitmap.height),
        (4, 4),
        "the fallback engine should have drawn this page"
    );
    assert!(marker.rendered.lock().unwrap().contains(&0));
    engine.close(handle);
}

#[test]
fn plain_pages_stay_with_the_pdf_engine() {
    let Some(path) = fixture_named("01-text-outline.pdf") else {
        return;
    };
    let marker = MarkerEngine::default();
    let engine = kitab_engine_pdf::RoutingEngine::new(PdfSceneEngine::new(), marker.clone());
    let (handle, _info) = engine.open(&path, None).unwrap();

    let bitmap = render_page(&engine, handle);
    assert_eq!(
        (bitmap.width, bitmap.height),
        (595, 842),
        "the PDF engine should have drawn this page"
    );
    assert!(
        marker.rendered.lock().unwrap().is_empty(),
        "nothing should render through the fallback"
    );
    // Opening reads the outline through the fallback once (D35) and closes the
    // handle again; pages are still the PDF engine's to draw.
    assert_eq!(
        marker.opened.lock().unwrap().len(),
        1,
        "opening reads the outline once through the fallback"
    );
    engine.close(handle);
}
#[test]
fn reports_which_pages_need_the_fallback() {
    let Some(path) = fixture_named("03-forms.pdf") else {
        return;
    };
    let engine = PdfSceneEngine::new();
    let (handle, _info) = engine.open(&path, None).unwrap();
    eprintln!(
        "path={:?} reason={:?}",
        engine.path_of(handle),
        engine.fallback_reason(handle, 0)
    );
    assert!(
        engine.fallback_reason(handle, 0).is_some(),
        "03-forms page 0 carries widget annotations"
    );
}

#[test]
fn annotation_without_an_appearance_stays_on_the_pdf_engine() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../示例 3.pdf");
    if !path.is_file() {
        return;
    }
    let marker = MarkerEngine::default();
    let engine = kitab_engine_pdf::RoutingEngine::new(PdfSceneEngine::new(), marker.clone());
    let (handle, _info) = engine.open(&path, None).unwrap();
    assert!(
        marker.rendered.lock().unwrap().is_empty(),
        "a CAD Square annotation without /AP must not force MuPDF rendering"
    );
    let bitmap = render_page(&engine, handle);
    assert_ne!(
        (bitmap.width, bitmap.height),
        (4, 4),
        "the PDF engine should have drawn this page"
    );
    assert!(
        marker.rendered.lock().unwrap().is_empty(),
        "rendering the page should stay on the PDF engine"
    );
    engine.close(handle);
}

#[test]
fn released_pdf_fallback_does_not_lock_the_source_file() {
    let Some(src) = fixture_named("03-forms.pdf") else {
        return;
    };
    let dir = std::env::temp_dir().join(format!("kitab-d120-release-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("forms.pdf");
    let away = dir.join("forms.away");
    std::fs::copy(&src, &path).unwrap();
    let engine =
        kitab_engine_pdf::RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
    let (handle, _info) = engine
        .open_styled_released(&path, None, kitab_core::BookStyle::default(), true)
        .unwrap();
    // Widget appearances make this page use the lazily opened MuPDF fallback.
    let _bitmap = engine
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
        .expect("the widget page renders through the fallback");
    assert!(
        std::fs::rename(&path, &away).is_ok(),
        "an open released PDF must not keep its source locked after fallback rendering"
    );
    engine.close(handle);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn zoom_renders_reuse_the_compiled_scene() {
    let Some(path) = fixture_named("01-text-outline.pdf") else {
        return;
    };
    let engine = PdfSceneEngine::new();
    let (handle, _info) = engine.open(&path, None).unwrap();
    let render = |scale: f32, tile: Option<kitab_core::TilePx>| {
        let started = std::time::Instant::now();
        let bitmap = engine
            .render(
                handle,
                RenderRequest {
                    page: 0,
                    scale,
                    rotation: 0,
                    tile,
                    generation: 0,
                },
            )
            .unwrap()
            .expect("renders");
        eprintln!(
            "  scale={scale} tile={tile:?} -> {:?} ({}x{})",
            started.elapsed(),
            bitmap.width,
            bitmap.height
        );
        started.elapsed()
    };
    eprintln!("cold page:");
    let cold = render(2.0, None);
    eprintln!("warm page:");
    // One warm render can be caught by noise (these are single-digit
    // milliseconds, and the other test binaries run at the same time), so the
    // warm side is the best of three.
    let warm = (0..3)
        .map(|_| render(2.0, None))
        .min_by(|a, b| a.partial_cmp(b).unwrap())
        .unwrap();
    let mut tiles = Vec::new();
    eprintln!("tiles at 4x:");
    for tile in [(0, 0), (1024, 0), (0, 1024), (1024, 1024)] {
        tiles.push(render(
            4.0,
            Some(kitab_core::TilePx {
                x: tile.0,
                y: tile.1,
                w: 512,
                h: 512,
            }),
        ));
    }
    eprintln!(
        "cold {cold:?}, warm {warm:?}, tiles max {:?}",
        tiles.iter().max().unwrap()
    );
    assert!(
        warm < cold,
        "a warm render should not pay compilation again"
    );
    engine.close(handle);
}
#[test]
fn huge_pages_render_within_a_pixel_budget() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../spike/fixtures/a0-poster.pdf");
    if !path.is_file() {
        return;
    }
    let engine = PdfSceneEngine::new();
    let (handle, _info) = engine.open(&path, None).unwrap();
    let started = std::time::Instant::now();
    let bitmap = engine
        .render(
            handle,
            RenderRequest {
                page: 0,
                scale: 4.0,
                rotation: 0,
                tile: None,
                generation: 0,
            },
        )
        .unwrap()
        .expect("renders");
    let took = started.elapsed();
    let pixels = u64::from(bitmap.width) * u64::from(bitmap.height);
    eprintln!(
        "A0 at 4x -> {}x{} ({pixels} px) in {took:?}",
        bitmap.width, bitmap.height
    );
    // 2384x3370 at 4x would be 128 MPix and half a gigabyte; the cap keeps it near 24 MPix.
    assert!(
        pixels <= 25_000_000,
        "page bitmap was not capped: {pixels} px"
    );
    assert!(took.as_millis() < 400, "capped render still took {took:?}");
    engine.close(handle);
}
