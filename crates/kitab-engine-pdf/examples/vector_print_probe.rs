//! Export a real document using the same router and layout as the print panel.
use kitab_engine_mupdf::MupdfEngine;
use kitab_engine_pdf::{PdfSceneEngine, RoutingEngine};
use kitab_print::{
    PageSize,
    layout::{self, PaperGeometry, PrintMode, PrintSettings, Rect},
};
use kitab_ui::engine::DocEngine;
use std::{path::PathBuf, sync::Arc};

fn main() -> Result<(), String> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() != 2 {
        return Err("usage: vector_print_probe <source.pdf> <new-output-directory>".into());
    }
    let source = PathBuf::from(&args[0]);
    let out = PathBuf::from(&args[1]);
    std::fs::create_dir_all(&out).map_err(|e| e.to_string())?;
    println!("Vector print probe: {}", source.display());
    let engine = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(1));
    let (doc, info) = engine.open(&source, None).map_err(|e| format!("{e:?}"))?;
    let pages: Vec<_> = info
        .page_sizes
        .iter()
        .take(8)
        .enumerate()
        .map(|(i, p)| (i as u32, PageSize { w: p.w, h: p.h }))
        .collect();
    for (name, mode) in [
        ("size", PrintMode::Size),
        ("nup", PrintMode::Nup),
        ("booklet", PrintMode::Booklet),
        ("poster", PrintMode::Poster),
    ] {
        let (w, h) = if mode == PrintMode::Booklet {
            (841.8898, 595.2756)
        } else {
            (595.2756, 841.8898)
        };
        let paper = PaperGeometry {
            width_pt: w,
            height_pt: h,
            printable: Rect {
                x: 0.0,
                y: 0.0,
                w,
                h,
            },
        };
        let settings = PrintSettings {
            mode,
            nup: 4,
            poster_percent: 120.0,
            labels: true,
            cut_marks: true,
            ..Default::default()
        };
        let plan = layout::plan(&pages, paper, &settings)?;
        let target = out.join(format!("{name}.pdf"));
        if target.exists() {
            return Err(format!("probe output already exists: {}", target.display()));
        }
        assert!(engine.export_print_pdf_when(doc, &plan, false, &target, Arc::new(|| true))?);
        let check = MupdfEngine::new(1);
        let (saved, meta) = check.open(&target, None).map_err(|e| format!("{e:?}"))?;
        assert_eq!(meta.page_count as usize, plan.sheets.len());
        let chars: usize = (0..meta.page_count)
            .map(|i| check.page_text(saved, i).unwrap_or_default().len())
            .sum();
        check.close(saved);
        println!(
            "{name}: {} sides, {chars} text bytes, {} file bytes",
            plan.sheets.len(),
            std::fs::metadata(target).map_err(|e| e.to_string())?.len()
        );
    }
    engine.close(doc);
    Ok(())
}
