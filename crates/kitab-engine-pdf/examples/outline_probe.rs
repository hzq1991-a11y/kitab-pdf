//! Compare PDF contents metadata with Kitab's original MuPDF path.
//!
//! Usage: outline_probe <report.txt> <document.pdf> [document.pdf ...]
//! This probe only opens documents and reads metadata; it never renders or writes PDFs.

use kitab_core::{DocInfo, OutlineItem};
use kitab_engine_mupdf::MupdfEngine;
use kitab_engine_pdf::{PdfSceneEngine, RoutingEngine};
use kitab_ui::DocEngine;
use std::fmt::Write as _;
use std::path::Path;

fn count(items: &[OutlineItem]) -> (usize, usize, usize) {
    items.iter().fold((0, 0, 0), |(total, pages, uris), item| {
        let children = count(&item.children);
        (
            total + 1 + children.0,
            pages + usize::from(item.page.is_some()) + children.1,
            uris + usize::from(item.uri.is_some()) + children.2,
        )
    })
}

fn describe(engine: &dyn DocEngine, path: &Path) -> Result<DocInfo, String> {
    let (handle, info) = engine.open(path, None).map_err(|e| format!("{e:?}"))?;
    engine.close(handle);
    Ok(info)
}

fn record(report: &mut String, name: &str, result: &Result<DocInfo, String>) {
    match result {
        Ok(info) => {
            let (total, pages, uris) = count(&info.outline);
            writeln!(
                report,
                "{name}: page_count={} roots={} total={total} page_targets={pages} uri_targets={uris}",
                info.page_count,
                info.outline.len()
            )
            .unwrap();
            for item in info.outline.iter().take(3) {
                writeln!(
                    report,
                    "  title={:?} page={:?} open={} children={}",
                    item.title,
                    item.page,
                    item.open,
                    item.children.len()
                )
                .unwrap();
            }
        }
        Err(error) => writeln!(report, "{name}: OPEN_ERROR {error}").unwrap(),
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let report_path = args
        .next()
        .ok_or("usage: outline_probe <report.txt> <pdf>...")?;
    let paths: Vec<_> = args.collect();
    if paths.is_empty() {
        return Err("provide at least one PDF".into());
    }
    println!("outline_probe: checking {} documents", paths.len());
    let pdf = PdfSceneEngine::new();
    let original = MupdfEngine::new(1);
    let router = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
    let mut report = String::from("PDF outline comparison (metadata only, no rendering)\n\n");
    let mut mismatches = 0;
    let mut errors = 0;
    for path in paths {
        let path = Path::new(&path);
        writeln!(report, "FILE {}", path.display()).unwrap();
        let native = describe(&pdf, path);
        let routed = describe(&router, path);
        let mupdf = describe(&original, path);
        record(&mut report, "PdfSceneEngine", &native);
        record(&mut report, "RoutingEngine", &routed);
        record(&mut report, "OriginalMuPDF", &mupdf);
        match (&native, &routed, &mupdf) {
            (Ok(native), Ok(routed), Ok(mupdf)) => {
                let same = native.outline == mupdf.outline && routed.outline == mupdf.outline;
                writeln!(report, "outline_equal_to_original={same}\n").unwrap();
                mismatches += usize::from(!same);
                println!(
                    "{}: native={} routed={} original={} equal={same}",
                    path.file_name().unwrap_or_default().to_string_lossy(),
                    count(&native.outline).0,
                    count(&routed.outline).0,
                    count(&mupdf.outline).0,
                );
            }
            _ => errors += 1,
        }
    }
    writeln!(
        report,
        "SUMMARY outline_mismatches={mismatches} open_error_files={errors}"
    )?;
    std::fs::write(&report_path, report)?;
    println!("Report: {}", Path::new(&report_path).display());
    if errors > 0 {
        return Err(format!("{errors} files could not be compared").into());
    }
    Ok(())
}
