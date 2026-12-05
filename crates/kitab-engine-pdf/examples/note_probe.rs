//! Probe the actual routed link -> mark -> note pipeline, with geometry for diagnosis.
//! Usage: note_probe <PDF> <output-directory>
use kitab_core::notes::{is_note_mark, text_in};
use kitab_core::{LinkTarget, TextChar};
use kitab_engine_mupdf::MupdfEngine;
use kitab_engine_pdf::{PdfSceneEngine, RoutingEngine};
use kitab_ui::engine::DocEngine;
use std::collections::BTreeMap;
use std::fmt::Write;
use std::path::PathBuf;

fn escaped(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let path = PathBuf::from(args.next().ok_or("usage: note_probe <PDF> <outdir>")?);
    let out = PathBuf::from(args.next().ok_or("missing output directory")?);
    println!("Probing note pipeline: {}", path.display());
    std::fs::create_dir_all(&out)?;
    let engine: Box<dyn DocEngine> = if args.next().is_some_and(|arg| arg == "--mupdf") {
        Box::new(MupdfEngine::new(1))
    } else {
        Box::new(RoutingEngine::new(
            PdfSceneEngine::new(),
            MupdfEngine::new(1),
        ))
    };
    let (doc, info) = engine
        .open(&path, None)
        .map_err(|error| format!("{error:?}"))?;
    let pages: Vec<Vec<TextChar>> = (0..info.page_count)
        .map(|page| engine.page_chars(doc, page))
        .collect();
    let mut notes = String::from("source\tlink\tmark\ttarget\ty\tnote\n");
    let mut count = 0;
    for page in 0..info.page_count {
        let chars = &pages[page as usize];
        let mut lines: BTreeMap<u32, Vec<&TextChar>> = BTreeMap::new();
        for ch in chars {
            lines.entry(ch.line).or_default().push(ch);
        }
        let mut report = String::from("line\tx\ty\tright\tbottom\ttext\n");
        for (line, chars) in lines {
            let x = chars.iter().map(|c| c.rect.x).fold(f32::INFINITY, f32::min);
            let y = chars.iter().map(|c| c.rect.y).fold(f32::INFINITY, f32::min);
            let right = chars
                .iter()
                .map(|c| c.rect.x + c.rect.w)
                .fold(f32::NEG_INFINITY, f32::max);
            let bottom = chars
                .iter()
                .map(|c| c.rect.y + c.rect.h)
                .fold(f32::NEG_INFINITY, f32::max);
            let text: String = chars.iter().map(|c| c.ch).collect();
            writeln!(
                &mut report,
                "{line}\t{x}\t{y}\t{right}\t{bottom}\t{}",
                escaped(&text)
            )?;
        }
        std::fs::write(out.join(format!("page-{}.tsv", page + 1)), report)?;
        for (index, link) in engine.links(doc, page).iter().enumerate() {
            let LinkTarget::Page { page: to, y } = link.target else {
                continue;
            };
            let mark = text_in(chars, link.rect);
            if !is_note_mark(&mark) {
                continue;
            }
            let text = engine.note_text(doc, page, link, &mark, 700);
            writeln!(
                &mut notes,
                "{}\t{index}\t{}\t{}\t{}\t{}",
                page + 1,
                escaped(&mark),
                to + 1,
                y.map_or_else(|| "-".into(), |v| v.to_string()),
                escaped(&text)
            )?;
            count += 1;
        }
    }
    std::fs::write(out.join("notes.tsv"), notes)?;
    engine.close(doc);
    println!(
        "pages={} note_marks={count} output={}",
        info.page_count,
        out.display()
    );
    Ok(())
}
