//! Open a PDF and report what happens to one page: sizes, annotations, scene
//! items, and whether the CPU and GPU renderers can draw it. Writes the CPU
//! render to `target/page-probe/page-N-cpu.png` so the page can be looked at.
//!
//! ```text
//! cargo run --release -p kitab-engine-pdf --example page_probe -- <file.pdf> <page-1-based>
//! ```

use std::path::{Path, PathBuf};

use kitab_core::{RenderRequest, Rendered, TilePx};
use kitab_engine_pdf::PdfSceneEngine;
use kitab_ui::engine::DocEngine;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = std::env::args().skip(1);
    let path = PathBuf::from(
        arguments
            .next()
            .ok_or("usage: page_probe <file.pdf> <page>")?,
    );
    let page: u32 = arguments
        .next()
        .ok_or("usage: page_probe <file.pdf> <page>")?
        .parse()?;

    let engine = PdfSceneEngine::new();
    let (doc, info) = match engine.open(&path, None) {
        Ok(opened) => opened,
        Err(error) => {
            println!("open failed: {error:?}");
            return Ok(());
        }
    };
    println!(
        "{:?}: {} pages, title {:?}",
        path.file_name(),
        info.page_count,
        info.title
    );
    if page == 0 || page > info.page_count {
        return Err(format!("page {page} is outside 1..={}", info.page_count).into());
    }
    let index = page - 1;
    // The rest of the command line, in any order: `x,y` makes this probe a tile
    // request (engine path, D26); a bare number is the CPU render's scale
    // (1.0 = 72 dpi), for comparing our rasteriser with a reference at the same size.
    let mut tile: Option<TilePx> = None;
    let mut cpu_scale = 1.0f32;
    for value in arguments {
        if value.contains(',') {
            let mut parts = value.split(',');
            let x: u32 = parts.next().ok_or("tile x?")?.trim().parse()?;
            let y: u32 = parts.next().ok_or("tile y?")?.trim().parse()?;
            tile = Some(TilePx {
                x,
                y,
                w: 512,
                h: 512,
            });
        } else {
            cpu_scale = value.trim().parse()?;
        }
    }
    let size = &info.page_sizes[index as usize];
    println!(
        "page {page}: {:.1} x {:.1} pt, fallback reason {:?}",
        size.w,
        size.h,
        engine.fallback_reason(doc, index)
    );

    let request = |scale: f32| RenderRequest {
        page: index,
        scale,
        rotation: 0,
        tile: tile,
        generation: 0,
    };

    // CPU path first: this is the reference the app falls back to.
    let started = std::time::Instant::now();
    match engine.render(doc, request(cpu_scale)) {
        Ok(Some(bitmap)) => println!(
            "cpu: {}x{} in {:.2} ms",
            bitmap.width,
            bitmap.height,
            started.elapsed().as_secs_f64() * 1000.0
        ),
        Ok(None) => println!("cpu: nothing (stale generation)"),
        Err(error) => println!("cpu: FAILED: {error}"),
    }

    // Then the GPU path, at the same scale and at 2x.
    engine.warm_gpu();
    for scale in [1.0f32, 2.0] {
        let started = std::time::Instant::now();
        match engine.render_shared(doc, request(scale)) {
            Ok(Some(Rendered::Shared(shared))) => println!(
                "gpu @{scale}: {}x{} handle=0x{:x} in {:.2} ms",
                shared.width,
                shared.height,
                shared.handle,
                started.elapsed().as_secs_f64() * 1000.0
            ),
            Ok(Some(Rendered::Bytes(bitmap))) => println!(
                "gpu @{scale}: fell back to bytes {}x{} in {:.2} ms",
                bitmap.width,
                bitmap.height,
                started.elapsed().as_secs_f64() * 1000.0
            ),
            Ok(None) => println!("gpu @{scale}: nothing (stale generation)"),
            Err(error) => println!("gpu @{scale}: FAILED: {error}"),
        }
    }
    println!("gpu counts (pages, fallbacks): {:?}", engine.gpu_counts());

    let out = Path::new("target/page-probe");
    std::fs::create_dir_all(out)?;
    if let Ok(Some(bitmap)) = engine.render(doc, request(cpu_scale)) {
        let mut rgba = bitmap.bgra.clone();
        for pixel in rgba.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        let file = out.join(format!("page-{page}-cpu.png"));
        image::save_buffer(
            &file,
            &rgba,
            bitmap.width,
            bitmap.height,
            image::ExtendedColorType::Rgba8,
        )?;
        println!("wrote {}", file.display());
    }
    Ok(())
}
