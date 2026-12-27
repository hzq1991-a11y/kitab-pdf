//! R3 stage profile on real PDF scenes: CPU scene selection/encoding,
//! Vello encode+submission, and waiting for GPU completion.
use kitab_pdf_scene::{PageScene, device::compile_page, hayro_syntax::Pdf};
use kitab_render_gpu::{GpuRenderer, RenderTimings};
use std::path::Path;

struct Sample {
    total_ms: f64,
    stages: RenderTimings,
}

fn median(values: &mut [f64]) -> f64 {
    values.sort_by(f64::total_cmp);
    values[values.len() / 2]
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = Path::new("..");
    let pdf_path = root.join("061e75b55d36b6084c8c5f5b75b87786ee7ad9f7.pdf");
    let pdf = Pdf::new(std::fs::read(&pdf_path)?).map_err(|e| format!("{e:?}"))?;
    let (vertical, _) = compile_page(&pdf, 0).map_err(|e| format!("{e:?}"))?;
    let dense_path = root.join("ZZZ4.pdf");
    let dense_pdf = Pdf::new(std::fs::read(&dense_path)?).map_err(|e| format!("{e:?}"))?;
    let (dense, _) = compile_page(&dense_pdf, 6).map_err(|e| format!("{e:?}"))?;
    let text_path = root.join("dist/fixtures/01-text-outline.pdf");
    let text_pdf = Pdf::new(std::fs::read(&text_path)?).map_err(|e| format!("{e:?}"))?;
    let (text, _) = compile_page(&text_pdf, 0).map_err(|e| format!("{e:?}"))?;
    let mut renderer = GpuRenderer::new()?;
    println!("adapter={}", renderer.adapter().name);
    let mut measure = |label: &str,
                       page: &PageScene,
                       scale: f64,
                       tile: Option<(u32, u32, u32, u32)>|
     -> Result<(), Box<dyn std::error::Error>> {
        let bounds = page.item_bounds();
        let run = |renderer: &mut GpuRenderer| -> Result<(f64, RenderTimings), Box<dyn std::error::Error>> {
            let started = std::time::Instant::now();
            match tile {
                Some((x, y, w, h)) => {
                    renderer.render_tile_with_check(page, scale, (x, y), (w, h), Some(&bounds), &|| true)?;
                }
                None => {
                    renderer.render_page_with(page, scale, Some(&bounds))?;
                }
            }
            Ok((started.elapsed().as_secs_f64() * 1000.0, renderer.last_render_timings()))
        };
        // First calls may build pipelines/atlases; samples are after warm-up.
        for _ in 0..3 {
            let _ = run(&mut renderer)?;
        }
        let mut samples = Vec::new();
        for _ in 0..15 {
            let (total_ms, stages) = run(&mut renderer)?;
            samples.push(Sample { total_ms, stages });
        }
        let mut total: Vec<_> = samples.iter().map(|s| s.total_ms).collect();
        let mut prepare: Vec<_> = samples
            .iter()
            .map(|s| s.stages.prepare_ns as f64 / 1e6)
            .collect();
        let mut encode: Vec<_> = samples
            .iter()
            .map(|s| s.stages.encode_submit_ns as f64 / 1e6)
            .collect();
        let mut wait: Vec<_> = samples
            .iter()
            .map(|s| s.stages.wait_ns as f64 / 1e6)
            .collect();
        let (total_m, prepare_m, encode_m, wait_m) = (
            median(&mut total),
            median(&mut prepare),
            median(&mut encode),
            median(&mut wait),
        );
        let sum = prepare_m + encode_m + wait_m;
        let percent = |part: f64| if sum > 0.0 { part * 100.0 / sum } else { 0.0 };
        println!(
            "{label}: items={} total_med_ms={total_m:.3} prepare_ms={prepare_m:.3} ({:.1}%) encode_submit_ms={encode_m:.3} ({:.1}%) wait_ms={wait_m:.3} ({:.1}%) stage_sum={sum:.3} unaccounted_ms={:.3}",
            page.items.len(),
            percent(prepare_m),
            percent(encode_m),
            percent(wait_m),
            total_m - sum
        );
        Ok(())
    };
    measure(
        "vertical-page-800w",
        &vertical,
        800.0 / f64::from(vertical.width),
        None,
    )?;
    measure(
        "vertical-tile-512-s3",
        &vertical,
        3.0,
        Some((512, 256, 512, 512)),
    )?;
    measure("text-page-1.37", &text, 1.37, None)?;
    measure("text-tile-512-s2.5", &text, 2.5, Some((512, 384, 512, 512)))?;
    measure("dense-tile-512-s3", &dense, 3.0, Some((0, 512, 512, 512)))?;
    Ok(())
}
