//! D116 engine-level probe: what the reader's GPU-first API returns for a
//! dense vector page at whole-page zoom levels and for 512-pixel tiles.
//!
//! Run with `KITAB_PDF_NO_GPU_CACHE=1` to time every request cold.
//!
//! ```text
//! d116_engine_zoom_probe <pdf> <page-1-based>
//! ```

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Instant;

use kitab_core::{RenderRequest, Rendered, TilePx};
use kitab_engine_pdf::PdfSceneEngine;
use kitab_ui::engine::DocEngine;

fn render_one(engine: &PdfSceneEngine, doc: u64, request: RenderRequest) -> (String, f64) {
    let started = Instant::now();
    let result = engine.render_shared(doc, request);
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    let description = match result {
        Ok(Some(Rendered::Shared(shared))) => format!(
            "gpu {}x{} handle=0x{:x} mask={}",
            shared.width,
            shared.height,
            shared.handle,
            shared.mask.is_some()
        ),
        Ok(Some(Rendered::Bytes(bitmap))) => {
            format!("cpu-bytes {}x{}", bitmap.width, bitmap.height)
        }
        Ok(None) => "none".to_string(),
        Err(error) => format!("error {error}"),
    };
    (description, ms)
}

fn render_cpu_one(engine: &PdfSceneEngine, doc: u64, request: RenderRequest) -> (String, f64) {
    let started = Instant::now();
    let result = engine.render(doc, request);
    let ms = started.elapsed().as_secs_f64() * 1000.0;
    let description = match result {
        Ok(Some(bitmap)) => format!("cpu {}x{}", bitmap.width, bitmap.height),
        Ok(None) => "none".to_string(),
        Err(error) => format!("error {error}"),
    };
    (description, ms)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args().skip(1);
    let path = PathBuf::from(
        args.next()
            .ok_or("usage: d116_engine_zoom_probe <pdf> <page>")?,
    );
    let page: u32 = args.next().ok_or("page?")?.parse()?;
    let mut out = String::new();
    let mut line = |text: String| {
        println!("{text}");
        let _ = writeln!(out, "{text}");
    };

    let engine = PdfSceneEngine::new();
    let (doc, info) = match engine.open(&path, None) {
        Ok(opened) => opened,
        Err(error) => {
            println!("open failed: {error:?}");
            return Ok(());
        }
    };
    let index = page - 1;
    let size = &info.page_sizes[index as usize];
    line(format!(
        "ENGINE file={} page={page} pages={} size={:.1}x{:.1}pt cache_disabled={} policy={:?}",
        path.display(),
        info.page_count,
        size.w,
        size.h,
        std::env::var_os("KITAB_PDF_NO_GPU_CACHE").is_some(),
        engine.renderer_policy()
    ));
    engine.warm_gpu();
    line(format!(
        "GPU counts after warm: {:?} policy_skips={}",
        engine.gpu_counts(),
        engine.gpu_policy_skips()
    ));

    for scale in [1.0f32, 1.31, 2.0, 3.0, 4.0] {
        let request = RenderRequest {
            page: index,
            scale,
            rotation: 0,
            tile: None,
            generation: 0,
        };
        let (kind, ms) = render_one(&engine, doc, request);
        line(format!(
            "ENGINE_WHOLE scale={scale:.3} ms={ms:.2} result={kind} counts={:?}",
            engine.gpu_counts()
        ));
        let (kind, ms) = render_cpu_one(
            &engine,
            doc,
            RenderRequest {
                page: index,
                scale,
                rotation: 0,
                tile: None,
                generation: 0,
            },
        );
        line(format!(
            "ENGINE_WHOLE_CPU scale={scale:.3} ms={ms:.2} result={kind}"
        ));
    }

    let sample_points: &[(f32, f32)] = &[
        (128.0, 384.0),
        (180.0, 350.0),
        (210.0, 300.0),
        (256.0, 320.0),
        (306.0, 396.0),
    ];
    for scale in [2.0f32, 2.5, 3.0, 4.0, 6.0, 8.0, 10.667] {
        let width = (size.w * scale).ceil() as u32;
        let height = (size.h * scale).ceil() as u32;
        let mut tiles: Vec<TilePx> = Vec::new();
        for &(x, y) in sample_points {
            let tx = (((x * scale) / 512.0).floor() as u32) * 512;
            let ty = (((y * scale) / 512.0).floor() as u32) * 512;
            if tx >= width || ty >= height {
                continue;
            }
            let tile = TilePx {
                x: tx,
                y: ty,
                w: 512.min(width - tx),
                h: 512.min(height - ty),
            };
            if tile.w > 0 && tile.h > 0 && !tiles.contains(&tile) {
                tiles.push(tile);
            }
        }
        for tile in tiles {
            for attempt in 0..2 {
                let request = RenderRequest {
                    page: index,
                    scale,
                    rotation: 0,
                    tile: Some(tile),
                    generation: 0,
                };
                let (kind, ms) = render_one(&engine, doc, request);
                line(format!(
                    "ENGINE_TILE scale={scale:.3} xy=({},{}) wh={}x{} attempt={} ms={ms:.2} result={kind}",
                    tile.x,
                    tile.y,
                    tile.w,
                    tile.h,
                    attempt + 1
                ));
            }
            let (kind, ms) = render_cpu_one(
                &engine,
                doc,
                RenderRequest {
                    page: index,
                    scale,
                    rotation: 0,
                    tile: Some(tile),
                    generation: 0,
                },
            );
            line(format!(
                "ENGINE_TILE_CPU scale={scale:.3} xy=({},{}) wh={}x{} ms={ms:.2} result={kind}",
                tile.x, tile.y, tile.w, tile.h
            ));
        }
    }
    line(format!(
        "ENGINE_FINAL counts={:?} policy_skips={}",
        engine.gpu_counts(),
        engine.gpu_policy_skips()
    ));
    if let Some(output) = args.next() {
        std::fs::write(output, out)?;
    }
    Ok(())
}
