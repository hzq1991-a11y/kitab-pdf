//! Reproducible whole-page chunk benchmark, including pixel snapshots.
//!
//! `cargo run --release -p kitab-render-gpu --example chunk_bench -- <pdf> <page-1-based> <output-dir> [reference-dir]`
//! Rendering is timed without readback; snapshots are taken after each sample set.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::{Context as _, Result, ensure};
use kitab_pdf_scene::{device::compile_page, hayro_syntax::Pdf};
use kitab_render_cpu::native::{SceneOptions, render_scene};
use kitab_render_gpu::GpuRenderer;

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let path = PathBuf::from(
        args.next()
            .context("usage: chunk_bench <pdf> <page> <out> [reference]")?,
    );
    let page_index = args
        .next()
        .context("page?")?
        .parse::<usize>()?
        .checked_sub(1)
        .context("page must start at 1")?;
    let output = PathBuf::from(args.next().context("output directory?")?);
    let reference = args.next().map(PathBuf::from);
    let cpu_check = args.next().as_deref() == Some("cpu");
    println!(
        "chunk benchmark: {} page {} -> {}",
        path.display(),
        page_index + 1,
        output.display()
    );
    std::fs::create_dir_all(&output)?;

    let started = Instant::now();
    let pdf =
        Pdf::new(std::fs::read(&path)?).map_err(|error| anyhow::anyhow!("open PDF: {error:?}"))?;
    let (page, skipped) = compile_page(&pdf, page_index)
        .map_err(|error| anyhow::anyhow!("compile page: {error:?}"))?;
    let compile_ms = started.elapsed().as_secs_f64() * 1000.0;
    let started = Instant::now();
    let bounds = page.item_bounds();
    let bounds_ms = started.elapsed().as_secs_f64() * 1000.0;
    let mut report = format!(
        "file={}\npage={}\nsize={}x{}\nitems={}\nskipped={}\ncompile_ms={compile_ms:.3}\nbounds_ms={bounds_ms:.3}\n",
        path.display(),
        page_index + 1,
        page.width,
        page.height,
        page.items.len(),
        skipped
    );
    writeln!(
        report,
        "vector_threads={}",
        std::env::var("KITAB_PDF_VECTOR_THREADS").unwrap_or_else(|_| "auto".to_string())
    )?;
    writeln!(
        report,
        "available_parallelism={}",
        std::thread::available_parallelism().map_or(1, usize::from)
    )?;
    let mut renderer = GpuRenderer::new()?;
    writeln!(report, "adapter={}", renderer.adapter().name)?;
    println!(
        "{} items, {skipped} skipped, compiled in {compile_ms:.2} ms; GPU {}",
        page.items.len(),
        renderer.adapter().name
    );

    for (index, scale) in [1.0, 1.31, 2.0].into_iter().enumerate() {
        renderer.release_textures();
        let started = Instant::now();
        let mut image = renderer.render_page_with(&page, scale, Some(&bounds))?;
        let first_ms = started.elapsed().as_secs_f64() * 1000.0;
        let mut timings = Vec::new();
        let mut scene_timings = Vec::new();
        for _ in 0..7 {
            let started = Instant::now();
            image = renderer.render_page_with(&page, scale, Some(&bounds))?;
            timings.push(started.elapsed().as_secs_f64() * 1000.0);
            scene_timings.push(renderer.chunk_stats().scene_us as f64 / 1000.0);
        }
        timings.sort_by(f64::total_cmp);
        scene_timings.sort_by(f64::total_cmp);
        let scene_median = scene_timings[scene_timings.len() / 2];
        let median = timings[timings.len() / 2];
        let stats = renderer.chunk_stats();
        println!(
            "scale={scale}: {}x{}, first {first_ms:.2} ms, median {median:.2} ms, scene {scene_median:.2} ms, best {:.2} ms, chunks={} allocations={} reuses={} scratch_max={:.1} MB",
            image.width,
            image.height,
            timings[0],
            stats.chunks,
            stats.allocations,
            stats.reuses,
            stats.peak_cached_bytes as f64 / (1024.0 * 1024.0)
        );
        writeln!(
            report,
            "scale={scale} width={} height={} first_ms={first_ms:.3} median_ms={median:.3} scene_median_ms={scene_median:.3} best_ms={:.3} chunks={} allocations={} reuses={} scratch_peak_bytes={} samples_ms={timings:.3?}",
            image.width,
            image.height,
            timings[0],
            stats.chunks,
            stats.allocations,
            stats.reuses,
            stats.peak_cached_bytes
        )?;
        ensure!(
            renderer.readbacks() == index as u64,
            "rendering unexpectedly read pixels back"
        );
        let pixels = renderer.read_pixels(&image)?;
        let filename = format!("scale-{index}.rgba");
        std::fs::write(output.join(filename.clone()), &pixels)?;
        image::save_buffer(
            output.join(format!("scale-{index}.png")),
            &pixels,
            image.width,
            image.height,
            image::ExtendedColorType::Rgba8,
        )?;
        if let Some(reference) = &reference {
            let expected = std::fs::read(reference.join(&filename))?;
            ensure!(
                pixels.len() == expected.len(),
                "snapshot size changed at scale {scale}"
            );
            let mut changed = 0usize;
            let mut maximum = 0u8;
            let mut sum = 0u64;
            for (a, b) in pixels.iter().zip(&expected) {
                let difference = a.abs_diff(*b);
                if difference != 0 {
                    changed += 1;
                }
                maximum = maximum.max(difference);
                sum += u64::from(difference);
            }
            let share = 100.0 * changed as f64 / pixels.len() as f64;
            println!(
                "scale={scale}: vs previous composite, changed channels {changed}/{} ({share:.4}%), max {maximum}, mean {:.6}",
                pixels.len(),
                sum as f64 / pixels.len() as f64
            );
            writeln!(
                report,
                "scale={scale} changed_channels={changed}/{} max_channel_diff={maximum}",
                pixels.len()
            )?;
            // The old path sampled each chunk through a textured quad; a direct
            // texel copy is expected to differ only on rounding at a seam.
            ensure!(
                maximum <= 1,
                "a texel copy changed a channel by {maximum} levels at scale {scale}"
            );
        }
        if cpu_check {
            let cpu = render_scene(
                &page,
                &SceneOptions {
                    scale,
                    white_background: true,
                },
            );
            let cpu = cpu.data_as_u8_slice();
            ensure!(
                cpu.len() == pixels.len(),
                "CPU and GPU disagree about the page size"
            );
            let (mean, over_32_pct) = against_cpu(&pixels, cpu, image.width, image.height);
            println!("scale={scale}: GPU vs CPU mean={mean:.3}, over32={over_32_pct:.3}%");
            writeln!(
                report,
                "scale={scale} gpu_vs_cpu_mean={mean:.4} over32_pct={over_32_pct:.4}"
            )?;
            // The absolute numbers depend on the page (this one is 233k sub-pixel
            // dots). The regression question is whether the new output is any
            // further from the CPU than what the composite pass produced.
            if let Some(reference) = reference.as_ref() {
                if let Ok(previous) = std::fs::read(reference.join(&filename)) {
                    let (old_mean, old_over) =
                        against_cpu(&previous, cpu, image.width, image.height);
                    println!(
                        "scale={scale}: previous composite vs CPU mean={old_mean:.3}, over32={old_over:.3}%"
                    );
                    writeln!(
                        report,
                        "scale={scale} previous_gpu_vs_cpu_mean={old_mean:.4} over32_pct={old_over:.4}"
                    )?;
                    ensure!(
                        mean <= old_mean + 0.01 && over_32_pct <= old_over + 0.01,
                        "the texel-copy output is further from the CPU than the composite was"
                    );
                }
            }
        }
    }
    std::fs::write(output.join("report.txt"), &report)?;
    println!("wrote {}", output.join("report.txt").display());
    Ok(())
}

/// GPU pixels (RGBA) against the CPU bitmap (BGRA): mean level difference and
/// the share of pixels with a channel more than 32 levels off.
fn against_cpu(gpu: &[u8], cpu: &[u8], width: u32, height: u32) -> (f64, f64) {
    let mut over_32 = 0usize;
    let mut sum = 0u64;
    for pixel in 0..width as usize * height as usize {
        let mut worst = 0u8;
        for (channel, cpu_channel) in [(0usize, 2usize), (1, 1), (2, 0)] {
            let difference = gpu[pixel * 4 + channel].abs_diff(cpu[pixel * 4 + cpu_channel]);
            worst = worst.max(difference);
            sum += u64::from(difference);
        }
        if worst > 32 {
            over_32 += 1;
        }
    }
    let pixels = u64::from(width) * u64::from(height);
    let pixels = pixels.max(1);
    let over_32_pct = 100.0 * over_32 as f64 / pixels as f64;
    let mean = sum as f64 / (pixels * 3) as f64;
    (mean, over_32_pct)
}
