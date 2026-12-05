//! Proves the router's write path: saving marks, extracting pages, a page tool, a
//! password change and an export all reach the fallback engine (D29).
//!
//! `RoutingEngine` used to stop at the trait's defaults for these, so Save answered "this
//! engine can't save marks" on every PDF. Run it on a copy of a real file:
//!
//! `cargo run --release --offline -p kitab-engine-pdf --example engine_write_probe -- <pdf>`

use kitab_core::{Mark, MarkShape, RectPt, Rgb8};
use kitab_engine_mupdf::MupdfEngine;
use kitab_engine_pdf::{PdfSceneEngine, RoutingEngine};
use kitab_ui::engine::{DocEngine, ExportKind, PageOp};

fn main() {
    let source = std::env::args()
        .nth(1)
        .expect("usage: engine_write_probe <pdf>");
    let dir = std::env::temp_dir().join("kitab-engine-write-probe");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("temp dir");
    let pdf = dir.join("probe.pdf");
    std::fs::copy(&source, &pdf).expect("copy the PDF");

    let engine = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::default_threads());
    let (doc, info) = engine.open(&pdf, None).expect("open the PDF");
    println!(
        "open: {}x{}, {} pages",
        info.page_sizes[0].w, info.page_sizes[0].h, info.page_count
    );

    let mark = Mark {
        page: 0,
        shape: MarkShape::Highlight {
            rects: vec![RectPt {
                x: 72.0,
                y: 72.0,
                w: 120.0,
                h: 18.0,
            }],
        },
        color: Rgb8 {
            r: 255,
            g: 220,
            b: 0,
        },
        width: 1.0,
        opacity: 0.4,
    };
    let before = engine.annotations(doc).len();
    println!(
        "write_marks: {:?}",
        engine.write_marks(&pdf, None, &[mark], &[], &pdf)
    );
    // The saved annotations are read back through a fresh handle, which is what a reopened
    // tab does.
    let (reopened, _) = engine.open(&pdf, None).expect("reopen the saved PDF");
    println!(
        "annotations: before={before} after={}",
        engine.annotations(reopened).len()
    );
    engine.close(reopened);

    let extracted = dir.join("pages.pdf");
    println!(
        "extract_pages: {:?}",
        engine.extract_pages(&pdf, None, &[0, 1], &extracted)
    );
    let rotated = dir.join("rotated.pdf");
    println!(
        "page_tool rotate: {:?}",
        engine.page_tool(&pdf, None, &PageOp::Rotate(vec![0], 90), &rotated)
    );
    let locked = dir.join("locked.pdf");
    println!(
        "set_password: {:?}",
        engine.set_password(&pdf, None, Some("secret"), &locked)
    );
    let exported = dir.join("text.md");
    println!(
        "export_document: {:?}",
        engine.export_document(&pdf, None, ExportKind::Markdown, &exported)
    );
    println!(
        "files: {:?}",
        std::fs::read_dir(&dir).map(|dir| dir.count())
    );
}
