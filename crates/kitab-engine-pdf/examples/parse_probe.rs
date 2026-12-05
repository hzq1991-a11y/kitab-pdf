//! Scan every page of a document: sizes, fallback reasons, CPU raster coverage,
//! text characters and the document's outline. Marks pages that look wrong.
//!
//! ```text
//! cargo run --release -p kitab-engine-pdf --example parse_probe -- <file.pdf>
//! ```

use kitab_core::RenderRequest;
use kitab_engine_mupdf::MupdfEngine;
use kitab_engine_pdf::{PdfSceneEngine, RoutingEngine};
use kitab_ui::engine::DocEngine;
use std::path::PathBuf;

/// Fraction of pixels darker than this count as ink on white paper.
fn ink_ratio(bitmap: &kitab_core::Bitmap) -> f64 {
    let dark = bitmap
        .bgra
        .chunks_exact(4)
        .filter(|pixel| pixel[0] < 200 && pixel[1] < 200 && pixel[2] < 200)
        .count();
    dark as f64 / (bitmap.width as f64 * bitmap.height as f64)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = PathBuf::from(
        std::env::args()
            .nth(1)
            .ok_or("usage: parse_probe <file.pdf>")?,
    );
    let mut problems = 0usize;

    let engine = PdfSceneEngine::new();
    let (doc, info) = match engine.open(&path, None) {
        Ok(opened) => opened,
        Err(error) => {
            println!("open FAILED: {error:?}");
            return Ok(());
        }
    };
    println!(
        "{:?}: {} pages, title {:?}, author {:?}",
        path.file_name(),
        info.page_count,
        info.title,
        info.author
    );

    // The router's outline: what Contents shows (D35). The same handle renders the
    // pages below, so Type3 pages take the MuPDF fallback (D36).
    let router = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
    let (handle, routed) = match router.open(&path, None) {
        Ok(opened) => opened,
        Err(error) => {
            println!("outline: router open FAILED: {error:?}");
            problems += 1;
            engine.close(doc);
            return Ok(());
        }
    };
    fn count(items: &[kitab_core::OutlineItem]) -> usize {
        items.iter().map(|item| 1 + count(&item.children)).sum()
    }
    println!(
        "outline: roots={} total={}",
        routed.outline.len(),
        count(&routed.outline)
    );

    for page in 0..info.page_count {
        let size = info.page_sizes[page as usize];
        let reason = engine.fallback_reason(doc, page);
        let chars = router.page_chars(handle, page).len();
        let text = router.page_text(handle, page).unwrap_or_default();
        let snippet: String = text.chars().take(60).collect();
        let request = RenderRequest {
            page,
            scale: 1.0,
            rotation: 0,
            tile: None,
            generation: 0,
        };
        let raster = match router.render(handle, request) {
            Ok(Some(bitmap)) => {
                let ratio = ink_ratio(&bitmap);
                format!(
                    "{}x{} ink={:.3}%",
                    bitmap.width,
                    bitmap.height,
                    ratio * 100.0
                )
            }
            Ok(None) => "nothing".to_string(),
            Err(error) => format!("FAILED: {error}"),
        };
        let suspicious = reason.is_some() || chars == 0 || raster.contains("FAILED");
        if suspicious {
            problems += 1;
        }
        println!(
            "p{:<3} {:.0}x{:.0}pt reason={reason:?} chars={chars:<5} {raster}{} text={snippet:?}",
            page + 1,
            size.w,
            size.h,
            if suspicious { "  <-- check" } else { "" }
        );
    }
    router.close(handle);
    engine.close(doc);
    println!("summary: pages={} suspicious={problems}", info.page_count);
    Ok(())
}
