//! Inspect every page without rasterizing it. Report missing outlines separately
//! from absent Unicode mappings, which are common in otherwise drawable PDFs.
//!
//! cargo run --release -p kitab-pdf-scene --example glyph_pipeline -- book.pdf report.tsv [zero-based-page...]
use kitab_pdf_scene::device::compile_page_at;
use kitab_pdf_scene::diagnostics::SceneDiagnostics;
use kitab_pdf_scene::hayro_syntax::Pdf;
use std::io::{BufWriter, Write};
use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let input = PathBuf::from(
        args.next()
            .ok_or("usage: glyph_pipeline <book.pdf> <report.tsv> [page...]")?,
    );
    let report = PathBuf::from(args.next().ok_or("a report path is required")?);
    let selected = args
        .map(|value| value.to_string_lossy().parse::<usize>())
        .collect::<Result<Vec<_>, _>>()?;
    println!(
        "glyph pipeline: {} -> {}",
        input.display(),
        report.display()
    );
    let pdf = Pdf::new(std::fs::read(&input)?).map_err(|error| format!("open PDF: {error:?}"))?;
    let pages: Vec<usize> = if selected.is_empty() {
        (0..pdf.pages().len()).collect()
    } else {
        selected
    };
    let mut out = BufWriter::new(std::fs::File::create(&report)?);
    writeln!(
        out,
        "page\titems\toutline_glyphs\ttype3_glyphs\tunmapped_glyphs\tmissing_glyphs\tempty_visible_outlines\tfailed_outlines\tfailed_type3\tunavailable_fonts\tfailed_images\tskipped\tfallback"
    )?;
    let mut totals = SceneDiagnostics::default();
    let mut skipped_total = 0;
    let mut suspect_pages = 0;
    for (index, &page) in pages.iter().enumerate() {
        let (scene, skipped, info) = compile_page_at(&pdf, page, 0.25)?;
        let d = info.diagnostics;
        totals.merge(d);
        skipped_total += skipped;
        let reason = d
            .fallback_reason()
            .or_else(|| (skipped > 0).then_some("unsupported drawing operation"));
        if let Some(reason) = reason {
            suspect_pages += 1;
            if suspect_pages <= 12 {
                println!("p{}: {reason}, skipped={skipped}, {d:?}", page + 1);
            }
        }
        writeln!(
            out,
            "{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}\t{}",
            page + 1,
            scene.items.len(),
            d.outline_glyphs,
            d.type3_glyphs,
            d.unmapped_glyphs,
            d.missing_glyphs,
            d.empty_visible_outlines,
            d.failed_outlines,
            d.failed_type3_glyphs,
            d.unavailable_fonts,
            d.failed_images,
            skipped,
            reason.unwrap_or("")
        )?;
        if (index + 1) % 100 == 0 {
            out.flush()?;
            println!("inspected {}/{} pages", index + 1, pages.len());
        }
    }
    out.flush()?;
    println!(
        "pages={} suspect_pages={suspect_pages} skipped={skipped_total} totals={totals:?}",
        pages.len()
    );
    Ok(())
}
