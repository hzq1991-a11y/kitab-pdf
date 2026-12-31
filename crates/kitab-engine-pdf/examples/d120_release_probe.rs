//! Probe whether a PDF opened through the router with `release_file=true`
//! keeps the source file locked for rename/delete, before and after drawing.
//!
//! Usage: d120_release_probe <pdf> <work-dir>

use kitab_core::{BookStyle, RenderRequest};
use kitab_engine_mupdf::MupdfEngine;
use kitab_engine_pdf::{PdfSceneEngine, RoutingEngine};
use kitab_ui::DocEngine;
use std::path::{Path, PathBuf};
use std::time::Instant;

fn try_rename(path: &Path, to: &Path) -> Result<(), std::io::Error> {
    std::fs::rename(path, to)
}

fn report(tag: &str, path: &Path, to: &Path) {
    match try_rename(path, to) {
        Ok(()) => {
            match try_rename(to, path) {
                Ok(()) => println!("{tag}: rename away OK (file unlocked)"),
                Err(e) => println!("{tag}: rename away OK, restore FAILED: {e}"),
            }
        }
        Err(e) => println!("{tag}: rename FAILED ({e})"),
    }
}

fn main() -> Result<(), String> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 2 {
        return Err("usage: d120_release_probe <pdf> <work-dir>".into());
    }
    let src = PathBuf::from(&args[0]);
    let dir = PathBuf::from(&args[1]);
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let work = dir.join("lock-probe.pdf");
    let away = dir.join("lock-probe.away");
    std::fs::copy(&src, &work).map_err(|e| e.to_string())?;

    let started = Instant::now();
    let router = RoutingEngine::new(PdfSceneEngine::new(), MupdfEngine::new(4));
    let (handle, info) = router
        .open_styled_released(&work, None, BookStyle::default(), true)
        .map_err(|e| format!("open: {e:?}"))?;
    println!(
        "opened pages={} in {:.1} ms",
        info.page_count,
        started.elapsed().as_secs_f64() * 1000.0
    );

    // Immediately: is the source still locked?
    report("after-open immediate", &work, &away);
    for delay in [1u64, 5, 20, 100, 500] {
        std::thread::sleep(std::time::Duration::from_millis(delay));
        report(&format!("after-open +{delay}ms"), &work, &away);
    }

    // Render every page once at a reasonable scale; annotated pages take the
    // MuPDF fallback, plain pages stay on hayro.
    for page in 0..info.page_count {
        let t = Instant::now();
        let req = RenderRequest {
            page,
            scale: 1.0,
            rotation: 0,
            tile: None,
            generation: 0,
        };
        match router.render(handle, req) {
            Ok(Some(bmp)) => println!(
                "render p{page}: {}x{} in {:.1} ms",
                bmp.width,
                bmp.height,
                t.elapsed().as_secs_f64() * 1000.0
            ),
            Ok(None) => println!("render p{page}: none"),
            Err(e) => println!("render p{page}: ERROR {e}"),
        }
        report(&format!("after-render p{page} immediate"), &work, &away);
        for delay in [1u64, 10, 100, 500, 1000] {
            std::thread::sleep(std::time::Duration::from_millis(delay));
            report(&format!("after-render p{page} +{delay}ms"), &work, &away);
        }
    }

    router.close(handle);
    for delay in [1u64, 10, 100] {
        std::thread::sleep(std::time::Duration::from_millis(delay));
        report(&format!("after-close +{delay}ms"), &work, &away);
    }
    Ok(())
}
