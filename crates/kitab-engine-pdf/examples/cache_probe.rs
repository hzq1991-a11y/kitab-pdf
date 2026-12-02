//! Report real GPU raster work separately from exact request cache hits.
//!
//! `cargo run --release -p kitab-engine-pdf --example cache_probe -- <pdf> <page-1-based>`
//! No readback or screenshot is included in any timed sample. Texture release
//! uses the same engine path as the idle reaper, without waiting for wall time.

use std::path::PathBuf;
use std::time::Instant;

use kitab_core::{RenderRequest, Rendered, SharedPage, TilePx};
use kitab_engine_pdf::PdfSceneEngine;
use kitab_ui::engine::{DocEngine, DocHandle};

type ProbeResult<T> = Result<T, Box<dyn std::error::Error>>;

fn shared(engine: &PdfSceneEngine, doc: DocHandle, req: RenderRequest) -> ProbeResult<SharedPage> {
    match engine.render_shared(doc, req)? {
        Some(Rendered::Shared(image)) => Ok(image),
        Some(Rendered::Bytes(_)) => Err("request fell back to CPU bytes".into()),
        None => Err("request was cancelled".into()),
    }
}

fn timed(
    engine: &PdfSceneEngine,
    doc: DocHandle,
    req: RenderRequest,
) -> ProbeResult<(SharedPage, f64)> {
    let started = Instant::now();
    let image = shared(engine, doc, req)?;
    Ok((image, started.elapsed().as_secs_f64() * 1000.0))
}

fn median(samples: &mut [f64]) -> f64 {
    samples.sort_by(f64::total_cmp);
    samples[samples.len() / 2]
}

fn run_case(
    engine: &PdfSceneEngine,
    doc: DocHandle,
    label: &str,
    req: RenderRequest,
) -> ProbeResult<String> {
    engine.set_gpu_cache_enabled(false);
    shared(engine, doc, req)?; // warm pipelines and the parsed scene
    let before = engine.gpu_counts();
    let hits_before = engine.gpu_cache_hits();
    let mut raster_ms = Vec::new();
    for _ in 0..7 {
        raster_ms.push(timed(engine, doc, req)?.1);
    }
    assert_eq!(
        engine.gpu_counts().0 - before.0,
        7,
        "raster samples must draw"
    );
    assert_eq!(engine.gpu_cache_hits(), hits_before);
    let raster_median = median(&mut raster_ms);

    engine.set_gpu_cache_enabled(true);
    engine.release_gpu_textures();
    let before = engine.gpu_counts();
    let (image, miss_ms) = timed(engine, doc, req)?;
    assert_eq!(
        engine.gpu_counts().0 - before.0,
        1,
        "first request must draw"
    );
    let hits_before = engine.gpu_cache_hits();
    let mut hit_ms = Vec::new();
    for _ in 0..7 {
        let (cached, elapsed) = timed(engine, doc, req)?;
        assert_eq!(
            cached, image,
            "cache must return the same completed texture"
        );
        hit_ms.push(elapsed);
    }
    assert_eq!(
        engine.gpu_counts().0 - before.0,
        1,
        "hits must skip real draws"
    );
    assert_eq!(engine.gpu_cache_hits() - hits_before, 7);
    let hit_median = median(&mut hit_ms);

    let exact_miss = match req.tile {
        Some(tile) => RenderRequest {
            tile: Some(TilePx {
                x: tile.x + 1,
                ..tile
            }),
            ..req
        },
        None => RenderRequest {
            scale: f32::from_bits(req.scale.to_bits() + 1),
            ..req
        },
    };
    let before = engine.gpu_counts().0;
    shared(engine, doc, exact_miss)?;
    assert_eq!(
        engine.gpu_counts().0 - before,
        1,
        "different exact pixels must miss"
    );
    let freed = engine.release_gpu_textures();
    let before = engine.gpu_counts().0;
    let (_, released_ms) = timed(engine, doc, req)?;
    assert_eq!(
        engine.gpu_counts().0 - before,
        1,
        "released results must draw again"
    );
    assert_eq!(engine.gpu_readbacks(), 0);
    let line = format!(
        "{label}: {}x{} raster_median_ms={raster_median:.3} cache_miss_ms={miss_ms:.3} hit_median_ms={hit_median:.4} hits=7 draws_during_hits=0 release_bytes={freed} after_release_draw_ms={released_ms:.3}",
        image.width, image.height
    );
    println!("{line}");
    Ok(line)
}

fn main() -> ProbeResult<()> {
    let mut args = std::env::args().skip(1);
    let path = PathBuf::from(
        args.next()
            .ok_or("usage: cache_probe <pdf> <page> [report]")?,
    );
    let page: u32 = args.next().ok_or("page?")?.parse()?;
    let report_path = args.next();
    let mut report = format!("GPU cache probe: {} page {page}\n", path.display());
    println!("GPU cache probe: {} page {page}", path.display());
    if std::env::var_os("KITAB_PDF_NO_GPU_CACHE").is_some() {
        return Err("unset KITAB_PDF_NO_GPU_CACHE to measure both misses and hits".into());
    }
    let engine = PdfSceneEngine::new();
    engine.warm_gpu();
    let (doc, info) = engine
        .open(&path, None)
        .map_err(|error| format!("open: {error:?}"))?;
    if page == 0 || page > info.page_count {
        return Err(format!("page must be inside 1..={}", info.page_count).into());
    }
    for scale in [1.0, 1.31, 2.0] {
        let req = RenderRequest {
            page: page - 1,
            scale,
            rotation: 0,
            tile: None,
            generation: 0,
        };
        report.push_str(&run_case(&engine, doc, &format!("whole@{scale}"), req)?);
        report.push('\n');
    }
    let req = RenderRequest {
        page: page - 1,
        scale: 4.0,
        rotation: 0,
        tile: Some(TilePx {
            x: 0,
            y: 0,
            w: 512,
            h: 512,
        }),
        generation: 0,
    };
    report.push_str(&run_case(&engine, doc, "tile@4", req)?);
    report.push('\n');
    let totals = format!(
        "totals: draws={} fallbacks={} hits={} readbacks={}",
        engine.gpu_counts().0,
        engine.gpu_counts().1,
        engine.gpu_cache_hits(),
        engine.gpu_readbacks()
    );
    println!("{totals}");
    report.push_str(&totals);
    report.push('\n');
    if let Some(path) = report_path {
        std::fs::write(&path, report.as_bytes())?;
    }
    engine.close(doc);
    Ok(())
}
