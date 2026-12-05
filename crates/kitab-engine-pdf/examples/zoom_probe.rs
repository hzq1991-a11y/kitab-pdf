//! What a zoom costs: one whole-page render against the six 512-pixel tiles a
//! viewport is asking for, at the zooms where the reader switches to tiles.
//!
//! ```text
//! cargo run --release -p kitab-engine-pdf --example zoom_probe -- <file.pdf> <page-1-based> [scale...]
//! ```

use std::path::PathBuf;
use std::time::Instant;

use kitab_core::{RenderRequest, TilePx};
use kitab_engine_pdf::PdfSceneEngine;
use kitab_ui::engine::DocEngine;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut arguments = std::env::args().skip(1);
    let path = PathBuf::from(
        arguments
            .next()
            .ok_or("usage: zoom_probe <file.pdf> <page> [scale]")?,
    );
    let page: u32 = arguments
        .next()
        .ok_or("usage: zoom_probe <file.pdf> <page> [scale]")?
        .parse()?;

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
    println!(
        "{page} of {}: {:.0}x{:.0} pt",
        info.page_count, size.w, size.h
    );

    let mut scales: Vec<f32> = arguments.filter_map(|a| a.parse().ok()).collect();
    if scales.is_empty() {
        scales = vec![1.0, 2.0, 4.0, 10.667];
    }

    let request = |scale: f32, tile: Option<TilePx>| RenderRequest {
        page: index,
        scale,
        rotation: 0,
        tile,
        generation: 0,
    };

    for scale in scales {
        let pixels = f64::from(size.w) * f64::from(scale) * f64::from(size.h) * f64::from(scale);
        let started = Instant::now();
        match engine.render(doc, request(scale, None)) {
            Ok(Some(bitmap)) => println!(
                "scale {scale:.3}: whole {:.1} Mpix in {:.0} ms",
                f64::from(bitmap.width) * f64::from(bitmap.height) / 1.0e6,
                started.elapsed().as_secs_f64() * 1.0e3
            ),
            Ok(None) => println!("scale {scale:.3}: whole not wanted"),
            Err(error) => println!(
                "scale {scale:.3}: whole {:.1} Mpix failed: {error}",
                pixels / 1.0e6
            ),
        }

        let mut tile_ms = Vec::new();
        for ty in 0..2u32 {
            for tx in 0..3u32 {
                let tile = TilePx {
                    x: 2048 + tx * 512,
                    y: 2048 + ty * 512,
                    w: 512,
                    h: 512,
                };
                let started = Instant::now();
                match engine.render(doc, request(scale, Some(tile))) {
                    Ok(_) => tile_ms.push(started.elapsed().as_secs_f64() * 1.0e3),
                    Err(error) => println!("  tile {tx},{ty} failed: {error}"),
                }
            }
        }
        if !tile_ms.is_empty() {
            let mut sorted = tile_ms.clone();
            sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
            println!(
                "  tiles: {} x 512x512, median {:.0} ms, all {:.0} ms",
                tile_ms.len(),
                sorted[sorted.len() / 2],
                tile_ms.iter().sum::<f64>()
            );
        }
    }
    Ok(())
}
