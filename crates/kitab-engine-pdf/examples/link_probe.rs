//! Exercise the actual routed DocEngine link API and save compact TSV evidence.
//! Usage: link_probe <output-directory> <PDF>...
use kitab_core::LinkTarget;
use kitab_engine_mupdf::MupdfEngine;
use kitab_engine_pdf::{PdfSceneEngine, RoutingEngine};
use kitab_ui::engine::DocEngine;
use std::fmt::Write;
use std::path::PathBuf;
use std::time::Instant;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let output = PathBuf::from(args.next().ok_or("usage: link_probe <outdir> <PDF>...")?);
    std::fs::create_dir_all(&output)?;
    let engine = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
    for path in args.map(PathBuf::from) {
        let (doc, info) = engine
            .open(&path, None)
            .map_err(|error| format!("{error:?}"))?;
        let start = Instant::now();
        let mut total = 0;
        let mut internal = 0;
        let mut report = String::from("source\tx\ty\tw\th\ttarget\tdest_page\tdest_y\n");
        for page in 0..info.page_count {
            for link in engine.links(doc, page) {
                total += 1;
                let rect = link.rect;
                let (kind, dest_page, dest_y) = match link.target {
                    LinkTarget::Page { page, y } => {
                        internal += 1;
                        (
                            "page".to_string(),
                            page.to_string(),
                            y.map_or_else(|| "-".into(), |y| y.to_string()),
                        )
                    }
                    LinkTarget::Uri(uri) => (format!("uri:{uri}"), "-".into(), "-".into()),
                };
                writeln!(
                    &mut report,
                    "{page}\t{}\t{}\t{}\t{}\t{kind}\t{dest_page}\t{dest_y}",
                    rect.x, rect.y, rect.w, rect.h
                )?;
            }
        }
        let elapsed = start.elapsed();
        let name = path
            .file_stem()
            .ok_or("missing PDF name")?
            .to_string_lossy();
        std::fs::write(output.join(format!("{name}-links.tsv")), report)?;
        println!(
            "{}: pages={} links={total} internal={internal} external={} scan_ms={:.3}",
            path.display(),
            info.page_count,
            total - internal,
            elapsed.as_secs_f64() * 1000.0
        );
        engine.close(doc);
    }
    Ok(())
}
