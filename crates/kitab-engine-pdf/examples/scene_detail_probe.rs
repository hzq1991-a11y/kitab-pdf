//! Check that a deep zoom recompiles the page at the requested image detail (D38).
//!
//! ```text
//! cargo run --release -p kitab-engine-pdf --example scene_detail_probe -- <file.pdf> [page]
//! ```
//!
//! Set `KITAB_PDF_TRACE=<file>` to see the `compile page=… detail=…` lines.

use kitab_core::RenderRequest;
use kitab_engine_pdf::PdfSceneEngine;
use kitab_ui::engine::DocEngine;

fn main() {
    let path = std::env::args()
        .nth(1)
        .expect("usage: scene_detail_probe <pdf> [page]");
    let page: u32 = std::env::args()
        .nth(2)
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);

    let engine = PdfSceneEngine::new();
    let (doc, info) = engine
        .open(std::path::Path::new(&path), None)
        .expect("open pdf");
    println!("opened {path} ({} pages, page {page})", info.page_count);

    for scale in [1.0f32, 4.0, 1.0, 4.0] {
        let started = std::time::Instant::now();
        let bitmap = engine
            .render(
                doc,
                RenderRequest {
                    page,
                    scale,
                    rotation: 0,
                    tile: None,
                    generation: 0,
                },
            )
            .expect("render")
            .expect("bitmap");
        println!(
            "scale={scale:<4} -> {}x{} in {:?}",
            bitmap.width,
            bitmap.height,
            started.elapsed()
        );
    }
    engine.close(doc);
}
